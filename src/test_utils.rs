use anyhow::Result;
use std::sync::atomic::{Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::io::Write;
use rand::Rng;

// 需要从main.rs导入的结构体和常量
pub use crate::{PerformanceStats, DataPacket, GpsData, SAMPLES_PER_SECOND, BUFFER_SIZE, SHOULD_STOP};

// 模拟ADC数据生成器 - 重写以匹配24位u8逻辑
pub struct MockAdcGenerator {
    channel_id: usize,
    frequency: f64,        // 信号频率
    amplitude: f64,        // 信号幅度
    noise_level: f64,      // 噪声水平
    sample_count: u64,     // 样本计数器
    sample_rate: u32,      // 采样率
}

impl MockAdcGenerator {
    pub fn new(channel_id: usize, sample_rate: u32) -> Self {
        // 每个通道不同的测试信号
        let (frequency, amplitude) = match channel_id {
            0 => (1000.0, 100000.0),   // 1kHz正弦波
            1 => (5000.0, 80000.0),    // 5kHz正弦波  
            2 => (10000.0, 60000.0),   // 10kHz正弦波
            _ => (1000.0, 100000.0),
        };
        
        Self {
            channel_id,
            frequency,
            amplitude,
            noise_level: 5000.0,
            sample_count: 0,
            sample_rate,
        }
    }
    
    // 生成24位数据批次 (每个样本3字节u8)
    pub fn generate_batch(&mut self, count: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(count * 3); // 每个样本3字节
        let mut rng = rand::thread_rng();
        
        for _ in 0..count {
            let t = self.sample_count as f64 / self.sample_rate as f64;
            
            // 基础信号：正弦波
            let signal = self.amplitude * (2.0 * std::f64::consts::PI * self.frequency * t).sin();
            
            // 添加噪声
            let noise = (rng.gen::<f64>() - 0.5) * self.noise_level;
            
            // 添加谐波
            let harmonic = 0.1 * self.amplitude * (4.0 * std::f64::consts::PI * self.frequency * t).sin();
            
            // 合成信号并偏移到正数范围
            let total = signal + noise + harmonic + 131071.0; // 偏移到18位中心
            
            // 限制到18位ADC范围 (0-262143)
            let sample: u32 = total.clamp(0.0, 262143.0) as u32;
            
            // 使用to_le_bytes()安全地转换
            let bytes = sample.to_le_bytes();
            data.push(bytes[0]);  // 低字节
            data.push(bytes[1]);  // 中字节  
            data.push(bytes[2]);  // 高字节 (忽略bytes[3])
            
            self.sample_count += 1;
        }
        
        data
    }
}

// 模拟GPS数据生成器
pub struct MockGpsGenerator {
    start_lat: f64,
    start_lon: f64,
    current_lat: f64,
    current_lon: f64,
    current_alt: f64,
    current_speed: f64,
    current_heading: f64,
    time_offset: f64,
    sequence: u64,
}

impl MockGpsGenerator {
    pub fn new() -> Self {
        // 模拟起始位置（北京天安门）
        let start_lat = 39.9042;
        let start_lon = 116.4074;
        
        Self {
            start_lat,
            start_lon,
            current_lat: start_lat,
            current_lon: start_lon,
            current_alt: 50.0,
            current_speed: 60.0, // km/h
            current_heading: 90.0, // 向东
            time_offset: 0.0,
            sequence: 0,
        }
    }
    
    // 生成下一个GPS数据点
    pub fn next_gps_data(&mut self) -> GpsData {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        
        // 模拟移动（简单的直线运动）
        let dt = 1.0; // 1秒间隔
        let distance_km = self.current_speed * dt / 3600.0; // 转换为km
        
        // 简单的坐标更新（忽略地球曲率）
        let lat_change = distance_km * self.current_heading.to_radians().cos() / 111.0;
        let lon_change = distance_km * self.current_heading.to_radians().sin() / 
                        (111.0 * self.current_lat.to_radians().cos());
        
        self.current_lat += lat_change;
        self.current_lon += lon_change;
        
        // 添加一些随机变化
        let mut rng = rand::thread_rng();
        self.current_speed += (rng.gen::<f64>() - 0.5) * 10.0;
        self.current_speed = self.current_speed.max(0.0).min(120.0);
        
        self.current_heading += (rng.gen::<f64>() - 0.5) * 20.0;
        self.current_heading = self.current_heading % 360.0;
        
        self.current_alt += (rng.gen::<f64>() - 0.5) * 5.0;
        self.current_alt = self.current_alt.max(0.0).min(1000.0);
        
        // 模拟GPS精度变化
        let satellites = 8 + (rng.gen::<f64>() * 4.0) as u8;
        let hdop = 0.8 + rng.gen::<f32>() * 2.0;
        let fix_quality = if satellites >= 6 { 2 } else { 1 };
        
        self.sequence += 1;
        
        GpsData {
            timestamp,
            gps_time: timestamp, // 直接使用f64
            latitude: self.current_lat + (rng.gen::<f64>() - 0.5) * 0.0001,
            longitude: self.current_lon + (rng.gen::<f64>() - 0.5) * 0.0001,
            altitude: self.current_alt,
            speed: self.current_speed,
            heading: self.current_heading,
            satellites,
            hdop,
            fix_quality,
            valid: 1, // 使用u8: 1表示true
        }
    }
}

// 测试模式下的ADC采集线程
pub fn mock_adc_acquisition_thread(
    channel_id: usize,
    dev_name: String,
    data_sender: std::sync::mpsc::Sender<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    println!("启动模拟ADC通道 {} 采集线程 ({}MSPS)...", 
             channel_id, SAMPLES_PER_SECOND as f64 / 1_000_000.0);
    
    let mut generator = MockAdcGenerator::new(channel_id, SAMPLES_PER_SECOND);
    let mut sequence = 0u64;
    
    // 模拟硬件缓冲区大小
    let batch_size = BUFFER_SIZE.min(10000); // 每次生成10K样本
    let batch_interval = Duration::from_nanos(
        (batch_size as u64 * 1_000_000_000) / SAMPLES_PER_SECOND as u64
    );
    
    let mut next_batch_time = std::time::Instant::now();
    let mut rng = rand::thread_rng();
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        // 等待到下一个批次时间
        let now = std::time::Instant::now();
        if now < next_batch_time {
            std::thread::sleep(next_batch_time - now);
        }
        
        // 生成模拟24位数据 (u8数组)
        let data = generator.generate_batch(batch_size);
        let samples_count = data.len() / 3; // 每3字节一个样本
        
        if !data.is_empty() {
            let packet = DataPacket {
                channel_id,
                sequence,
                timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                data,
            };
            
            // 更新统计
            stats.samples_collected.fetch_add(samples_count as u64, Ordering::Relaxed);
            
            // 发送数据包
            if data_sender.send(packet).is_err() {
                break; // 接收端关闭
            }
            
            sequence += 1;
        }
        
        // 计算下一个批次时间
        next_batch_time += batch_interval;
        
        // 偶尔模拟一些"硬件问题"
        if sequence % 10000 == 0 && rng.gen::<f64>() < 0.001 {
            stats.buffer_overruns.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    
    println!("模拟ADC通道 {} 采集线程退出", channel_id);
    Ok(())
}

// 测试模式下的GPS线程
pub fn mock_gps_thread(stats: Arc<PerformanceStats>, data_dir: String) -> Result<()> {
    println!("启动GPS采集+存储线程 (测试模式)...");
    
    let mut generator = MockGpsGenerator::new();
    let gps_interval = Duration::from_millis(1000); // 1Hz
    
    // 修复：使用正确的data_dir路径
    let gps_file_path = format!("{}/gps_data.bin", data_dir);
    let mut gps_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&gps_file_path)?;
    
    println!("📍 GPS数据将保存到: {}", gps_file_path);
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let gps_data = generator.next_gps_data();
        
        // 直接写入文件
        let bytes = gps_data.to_bytes();
        gps_file.write_all(&bytes)?;
        
        stats.gps_packets.fetch_add(1, Ordering::Relaxed);
        
        std::thread::sleep(gps_interval);
    }
    
    gps_file.flush()?;
    println!("GPS线程退出");
    Ok(())
}

// 测试工具函数
pub mod test_helpers {
    use super::*;
    
    // 验证生成的数据质量
    pub fn validate_adc_data(data: &[u8], channel_id: usize) -> bool {
        if data.len() % 3 != 0 {
            println!("❌ 数据长度不是3的倍数");
            return false;
        }
        
        let sample_count = data.len() / 3;
        if sample_count == 0 {
            println!("❌ 没有有效样本");
            return false;
        }
        
        // 检查数据范围（18位ADC: 0-262143）
        let mut valid_samples = 0;
        for i in 0..sample_count {
            let offset = i * 3;
            if offset + 2 < data.len() {
                let sample = (data[offset] as u32) | 
                           ((data[offset + 1] as u32) << 8) | 
                           ((data[offset + 2] as u32) << 16);
                
                if sample <= 262143 {
                    valid_samples += 1;
                }
            }
        }
        
        let valid_ratio = valid_samples as f64 / sample_count as f64;
        println!("通道 {}: {}/{} 样本有效 ({:.1}%)", 
                 channel_id, valid_samples, sample_count, valid_ratio * 100.0);
        
        valid_ratio > 0.95 // 95%以上样本有效
    }
    
    // 验证GPS数据质量
    pub fn validate_gps_data(gps_data: &GpsData) -> bool {
        // 检查坐标范围
        if gps_data.latitude < -90.0 || gps_data.latitude > 90.0 {
            return false;
        }
        if gps_data.longitude < -180.0 || gps_data.longitude > 180.0 {
            return false;
        }
        
        // 检查其他字段
        if gps_data.satellites > 20 || gps_data.hdop < 0.0 || gps_data.hdop > 10.0 {
            return false;
        }
        
        true
    }
    
    // 性能测试
    pub fn run_performance_test(duration_secs: u64) -> Result<()> {
        println!("🧪 开始性能测试 ({}秒)...", duration_secs);
        
        let start_time = std::time::Instant::now();
        let stats = Arc::new(PerformanceStats::new());
        
        // 启动测试线程
        let (data_sender, data_receiver) = std::sync::mpsc::channel();
        
        // 启动模拟ADC线程
        for i in 0..3 {
            let sender = data_sender.clone();
            let stats_clone = stats.clone();
            std::thread::spawn(move || {
                if let Err(e) = mock_adc_acquisition_thread(i, format!("test_device{}", i), sender, stats_clone) {
                    eprintln!("测试ADC线程 {} 错误: {}", i, e);
                }
            });
        }
        
        // 启动GPS线程
        let stats_clone = stats.clone();
        std::thread::spawn(move || {
            if let Err(e) = mock_gps_thread(stats_clone,"test_data_dir".to_string()) {
                eprintln!("测试GPS线程错误: {}", e);
            }
        });
        
        // 简单的数据接收器（用于测试）
        std::thread::spawn(move || {
            let mut total_bytes = 0u64;
            while let Ok(packet) = data_receiver.recv() {
                total_bytes += packet.data.len() as u64;
                
                // 验证数据质量
                if !validate_adc_data(&packet.data, packet.channel_id) {
                    eprintln!("❌ 通道 {} 数据验证失败", packet.channel_id);
                }
            }
            println!("📊 测试期间接收总字节数: {}", total_bytes);
        });
        
        // 等待测试完成
        std::thread::sleep(Duration::from_secs(duration_secs));
        SHOULD_STOP.store(true, Ordering::Relaxed);
        
        let elapsed = start_time.elapsed();
        println!("✅ 性能测试完成，耗时: {:.2}秒", elapsed.as_secs_f64());
        
        // 输出统计信息
        stats.report();
        
        Ok(())
    }
} 
