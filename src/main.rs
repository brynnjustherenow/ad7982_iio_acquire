
use libiio::{Context, Buffer};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use std::fs::OpenOptions;
use std::io::{Write, Seek, SeekFrom};
use memmap2::MmapMut;
use std::env;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

// 全局配置
const TEST_MODE: bool = false; // 或者通过环境变量控制
const CHANNELS: [&str; 3] = if TEST_MODE {
    ["test_device0", "test_device1", "test_device2"]
} else {
    ["iio:device0", "iio:device1", "iio:device2"]
};

// 检查是否为测试模式
fn is_test_mode() -> bool {
    env::var("ADC_TEST_MODE").unwrap_or_default() == "1" || TEST_MODE
}

const SAMPLES_PER_SECOND: u32 = 1_000_000; // 每秒100万个点
const BUFFER_SIZE: usize = 100_000; // 100K samples buffer (100ms数据)
const PWM_CHIPS: [u32; 3] = [0, 0, 0]; // PWM芯片编号
const PWM_CHANNELS: [u32; 3] = [0, 1, 2]; // PWM通道编号

static SHOULD_STOP: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct DataPacket {
    channel_id: usize,
    data: Vec<u16>,
    timestamp: Instant,
    sequence: u64,
    samples_count: usize,
}

struct PerformanceStats {
    samples_collected: AtomicU64,
    bytes_written: AtomicU64,
    buffer_overruns: AtomicU64,
    acquisition_errors: AtomicU64,
    gps_packets: AtomicU64,
}

impl PerformanceStats {
    fn new() -> Self {
        Self {
            samples_collected: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            buffer_overruns: AtomicU64::new(0),
            acquisition_errors: AtomicU64::new(0),
            gps_packets: AtomicU64::new(0),
        }
    }
    
    fn report(&self) {
        let samples = self.samples_collected.load(Ordering::Relaxed);
        let bytes = self.bytes_written.load(Ordering::Relaxed);
        let overruns = self.buffer_overruns.load(Ordering::Relaxed);
        let errors = self.acquisition_errors.load(Ordering::Relaxed);
        let gps_packets = self.gps_packets.load(Ordering::Relaxed);
        
        println!(
            "性能统计 - 采集: {} M samples, 写入: {} MB, 溢出: {}, 错误: {}, GPS数据包: {}",
            samples / 1_000_000,
            bytes / 1024 / 1024,
            overruns,
            errors,
            gps_packets
        );
    }
}

// PWM硬件定时控制器
struct PWMController {
    frequency_hz: u32,
    duty_cycle_percent: u32,
}

impl PWMController {
    fn new(frequency_hz: u32) -> Self {
        Self {
            frequency_hz,
            duty_cycle_percent: 50, // 50%占空比
        }
    }
    
    // 配置单个PWM通道
    fn setup_pwm_channel(&self, chip: u32, channel: u32) -> Result<()> {
        let period_ns = 1_000_000_000 / self.frequency_hz;
        let duty_ns = period_ns * self.duty_cycle_percent / 100;
        
        let pwm_base = format!("/sys/class/pwm/pwmchip{}", chip);
        let pwm_channel_base = format!("{}/pwm{}", pwm_base, channel);
        
        // 1. 导出PWM通道
        if let Ok(mut export) = OpenOptions::new().write(true).open(format!("{}/export", pwm_base)) {
            let _ = export.write_all(channel.to_string().as_bytes());
        }
        
        // 等待设备文件创建
        std::thread::sleep(Duration::from_millis(100));
        
        // 2. 设置周期
        let mut period_file = OpenOptions::new()
            .write(true)
            .open(format!("{}/period", pwm_channel_base))?;
        period_file.write_all(period_ns.to_string().as_bytes())?;
        
        // 3. 设置占空比
        let mut duty_file = OpenOptions::new()
            .write(true)
            .open(format!("{}/duty_cycle", pwm_channel_base))?;
        duty_file.write_all(duty_ns.to_string().as_bytes())?;
        
        // 4. 设置极性（正极性）
        if let Ok(mut polarity_file) = OpenOptions::new()
            .write(true)
            .open(format!("{}/polarity", pwm_channel_base)) {
            let _ = polarity_file.write_all(b"normal");
        }
        
        println!("PWM{}:{} 配置完成 - 频率: {}Hz, 周期: {}ns, 占空比: {}%", 
                 chip, channel, self.frequency_hz, period_ns, self.duty_cycle_percent);
        
        Ok(())
    }
    
    // 启用PWM通道
    fn enable_pwm_channel(&self, chip: u32, channel: u32) -> Result<()> {
        let pwm_channel_base = format!("/sys/class/pwm/pwmchip{}/pwm{}", chip, channel);
        
        let mut enable_file = OpenOptions::new()
            .write(true)
            .open(format!("{}/enable", pwm_channel_base))?;
        enable_file.write_all(b"1")?;
        
        println!("PWM{}:{} 已启用", chip, channel);
        Ok(())
    }
    
    // 禁用PWM通道
    fn disable_pwm_channel(&self, chip: u32, channel: u32) -> Result<()> {
        let pwm_channel_base = format!("/sys/class/pwm/pwmchip{}/pwm{}", chip, channel);
        
        if let Ok(mut enable_file) = OpenOptions::new()
            .write(true)
            .open(format!("{}/enable", pwm_channel_base)) {
            let _ = enable_file.write_all(b"0");
        }
        
        println!("PWM{}:{} 已禁用", chip, channel);
        Ok(())
    }
    
    // 配置所有PWM通道
    fn setup_all_channels(&self) -> Result<()> {
        println!("配置PWM硬件定时器...");
        
        for i in 0..CHANNELS.len() {
            self.setup_pwm_channel(PWM_CHIPS[i], PWM_CHANNELS[i])?;
        }
        
        println!("所有PWM通道配置完成");
        Ok(())
    }
    
    // 启用所有PWM通道
    fn enable_all_channels(&self) -> Result<()> {
        println!("启用PWM硬件定时器...");
        
        for i in 0..CHANNELS.len() {
            self.enable_pwm_channel(PWM_CHIPS[i], PWM_CHANNELS[i])?;
        }
        
        println!("所有PWM通道已启用，开始硬件定时采集");
        Ok(())
    }
    
    // 禁用所有PWM通道
    fn disable_all_channels(&self) -> Result<()> {
        println!("禁用PWM硬件定时器...");
        
        for i in 0..CHANNELS.len() {
            let _ = self.disable_pwm_channel(PWM_CHIPS[i], PWM_CHANNELS[i]);
        }
        
        println!("所有PWM通道已禁用");
        Ok(())
    }
}

// PWM驱动的高性能采集线程
fn pwm_driven_acquisition_thread(
    channel_id: usize,
    dev_name: String,
    ctx: Context,
    data_sender: mpsc::Sender<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    let dev = ctx.find_device(&dev_name)
        .ok_or_else(|| anyhow::anyhow!("设备 {} 未找到", dev_name))?;
    
    let ch = dev.find_channel("voltage0", false)
        .ok_or_else(|| anyhow::anyhow!("通道 voltage0 未找到"))?;
    ch.enable();
    
    // 创建大buffer，让PWM+DMA连续工作
    let mut buf = Buffer::create(dev, BUFFER_SIZE)?;
    let mut sequence = 0u64;
    
    println!("通道 {} 开始PWM驱动采集 ({}MSPS, buffer: {}K samples)...", 
             channel_id, SAMPLES_PER_SECOND as f64 / 1_000_000.0, BUFFER_SIZE / 1000);
    
    // 等待PWM启动
    std::thread::sleep(Duration::from_millis(100));
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let start_time = Instant::now();
        
        // 等待硬件填满buffer（由PWM+DMA驱动，无软件时间抖动）
        match buf.refill() {
            Ok(_) => {
                let data = buf.read::<u16>().to_vec();
                let samples_count = data.len();
                
                if samples_count > 0 {
                    let packet = DataPacket {
                        channel_id,
                        data,
                        timestamp: start_time,
                        sequence,
                        samples_count,
                    };
                    
                    // 更新统计
                    stats.samples_collected.fetch_add(samples_count as u64, Ordering::Relaxed);
                    
                    // 发送数据包
                    if data_sender.send(packet).is_err() {
                        break; // 接收端关闭
                    }
                    
                    sequence += 1;
                } else {
                    // Buffer为空，可能是硬件问题
                    stats.buffer_overruns.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => {
                eprintln!("通道 {} 采集失败: {}", channel_id, e);
                stats.acquisition_errors.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    
    println!("通道 {} PWM采集线程退出", channel_id);
    Ok(())
}

// 模拟ADC数据生成器
struct MockAdcGenerator {
    channel_id: usize,
    frequency: f64,        // 信号频率
    amplitude: f64,        // 信号幅度
    noise_level: f64,      // 噪声水平
    sample_count: u64,     // 样本计数器
    sample_rate: u32,      // 采样率
}

impl MockAdcGenerator {
    fn new(channel_id: usize, sample_rate: u32) -> Self {
        // 每个通道不同的测试信号
        let (frequency, amplitude) = match channel_id {
            0 => (1000.0, 30000.0),    // 1kHz正弦波
            1 => (5000.0, 25000.0),    // 5kHz正弦波  
            2 => (10000.0, 20000.0),   // 10kHz正弦波
            _ => (1000.0, 30000.0),
        };
        
        Self {
            channel_id,
            frequency,
            amplitude,
            noise_level: 1000.0,
            sample_count: 0,
            sample_rate,
        }
    }
    
    // 生成下一个样本
    fn next_sample(&mut self) -> u16 {
        let t = self.sample_count as f64 / self.sample_rate as f64;
        
        // 基础信号：正弦波
        let signal = self.amplitude * (2.0 * std::f64::consts::PI * self.frequency * t).sin();
        
        // 添加噪声
        let noise = (rand::random::<f64>() - 0.5) * self.noise_level;
        
        // 添加一些复杂波形
        let harmonic = 0.1 * self.amplitude * (4.0 * std::f64::consts::PI * self.frequency * t).sin();
        
        let total = signal + noise + harmonic + 32768.0; // 偏移到正数范围
        
        self.sample_count += 1;
        
        // 限制到18位ADC范围 (0-262143)
        total.clamp(0.0, 262143.0) as u16
    }
    
    // 批量生成样本
    fn generate_batch(&mut self, count: usize) -> Vec<u16> {
        (0..count).map(|_| self.next_sample()).collect()
    }
}

// 模拟ADC采集线程
fn mock_adc_acquisition_thread(
    channel_id: usize,
    dev_name: String,
    data_sender: mpsc::Sender<DataPacket>,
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
    
    let mut last_batch_time = Instant::now();
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let start_time = Instant::now();
        
        // 生成模拟数据
        let data = generator.generate_batch(batch_size);
        let samples_count = data.len();
        
        if samples_count > 0 {
            let packet = DataPacket {
                channel_id,
                data,
                timestamp: start_time,
                sequence,
                samples_count,
            };
            
            // 更新统计
            stats.samples_collected.fetch_add(samples_count as u64, Ordering::Relaxed);
            
            // 发送数据包
            if data_sender.send(packet).is_err() {
                break; // 接收端关闭
            }
            
            sequence += 1;
        }
        
        // 精确定时，模拟真实采样率
        let elapsed = last_batch_time.elapsed();
        if elapsed < batch_interval {
            std::thread::sleep(batch_interval - elapsed);
        }
        last_batch_time = Instant::now();
        
        // 偶尔模拟一些"硬件问题"
        if sequence % 10000 == 0 && rand::random::<f64>() < 0.001 {
            stats.buffer_overruns.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    
    println!("模拟ADC通道 {} 采集线程退出", channel_id);
    Ok(())
}

// 动态mmap配置
const INITIAL_MMAP_SIZE: usize = 64 * 1024 * 1024;  // 64MB初始大小
const MMAP_GROWTH_SIZE: usize = 64 * 1024 * 1024;   // 64MB增长步长
const MMAP_SYNC_INTERVAL: Duration = Duration::from_millis(500);
const MMAP_EXPAND_THRESHOLD: f64 = 0.8; // 80%使用率时扩展

struct DynamicMmapWriter {
    file: std::fs::File,
    mmap: Option<MmapMut>,
    current_size: usize,
    write_position: usize,
    channel_id: usize,
}

impl DynamicMmapWriter {
    fn new(channel_id: usize, filename: &str) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(filename)?;
        
        // 初始分配
        file.seek(SeekFrom::Start(INITIAL_MMAP_SIZE as u64 - 1))?;
        file.write_all(&[0])?;
        file.seek(SeekFrom::Start(0))?;
        
        let mmap = match unsafe { MmapMut::map_mut(&file) } {
            Ok(mmap) => {
                println!("通道 {} 初始化mmap: {} MB", channel_id, INITIAL_MMAP_SIZE / 1024 / 1024);
                Some(mmap)
            }
            Err(e) => {
                eprintln!("通道 {} mmap初始化失败: {}", channel_id, e);
                None
            }
        };
        
        Ok(Self {
            file,
            mmap,
            current_size: INITIAL_MMAP_SIZE,
            write_position: 0,
            channel_id,
        })
    }
    
    fn expand_if_needed(&mut self, additional_bytes: usize) -> Result<()> {
        if self.mmap.is_none() {
            return Ok(()); // 已经回退到普通写入模式
        }
        
        let needed_size = self.write_position + additional_bytes;
        let usage_ratio = needed_size as f64 / self.current_size as f64;
        
        if usage_ratio > MMAP_EXPAND_THRESHOLD {
            let new_size = self.current_size + MMAP_GROWTH_SIZE;
            
            println!("通道 {} 扩展mmap: {} MB -> {} MB", 
                     self.channel_id, 
                     self.current_size / 1024 / 1024,
                     new_size / 1024 / 1024);
            
            // 先同步当前数据
            if let Some(ref mut mmap) = self.mmap {
                mmap.flush()?;
            }
            
            // 扩展文件
            self.file.seek(SeekFrom::Start(new_size as u64 - 1))?;
            self.file.write_all(&[0])?;
            self.file.flush()?;
            
            // 重新映射
            match unsafe { MmapMut::map_mut(&self.file) } {
                Ok(new_mmap) => {
                    self.mmap = Some(new_mmap);
                    self.current_size = new_size;
                }
                Err(e) => {
                    eprintln!("通道 {} mmap扩展失败，回退到普通写入: {}", self.channel_id, e);
                    self.mmap = None;
                }
            }
        }
        
        Ok(())
    }
    
    fn write_data(&mut self, data: &[u8]) -> Result<usize> {
        if let Some(ref mut mmap) = self.mmap {
            // 检查是否需要扩展
            self.expand_if_needed(data.len())?;
            
            if let Some(ref mut mmap) = self.mmap {
                // mmap模式：直接内存拷贝
                if self.write_position + data.len() <= self.current_size {
                    let dst = &mut mmap[self.write_position..self.write_position + data.len()];
                    dst.copy_from_slice(data);
                    self.write_position += data.len();
                    return Ok(data.len());
                } else {
                    eprintln!("通道 {} mmap空间计算错误，回退到普通写入", self.channel_id);
                    self.mmap = None;
                }
            }
        }
        
        // 回退到普通写入
        self.file.write_all(data)?;
        Ok(data.len())
    }
    
    fn sync(&mut self) -> Result<()> {
        match self.mmap.as_mut() {
            Some(mut mmap) => mmap.flush()?,
            None => self.file.flush()?,
        }
        Ok(())
    }
    
    fn finalize(&mut self) -> Result<()> {
        // 同步数据
        self.sync()?;
        
        // 如果使用mmap，截断文件到实际大小
        if self.mmap.is_some() && self.write_position < self.current_size {
            self.file.set_len(self.write_position as u64)?;
            println!("通道 {} 最终文件大小: {} MB", 
                     self.channel_id, 
                     self.write_position / 1024 / 1024);
        }
        
        Ok(())
    }
}

fn high_performance_storage_thread(
    data_receiver: mpsc::Receiver<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    let mut writers: std::collections::HashMap<usize, DynamicMmapWriter> = std::collections::HashMap::new();
    let mut fallback_buffers: std::collections::HashMap<usize, Vec<u8>> = std::collections::HashMap::new();
    
    // 初始化每个通道的写入器
    for i in 0..CHANNELS.len() {
        let filename = format!("ch{}_1msps_data.bin", i);
        
        match DynamicMmapWriter::new(i, &filename) {
            Ok(writer) => {
                writers.insert(i, writer);
            }
            Err(e) => {
                eprintln!("通道 {} 初始化失败，使用缓冲模式: {}", i, e);
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&filename)?;
                fallback_buffers.insert(i, Vec::with_capacity(600_000));
            }
        }
    }
    
    let mut last_sync = Instant::now();
    let mut last_flush = Instant::now();
    let flush_interval = Duration::from_millis(100);
    
    while let Ok(packet) = data_receiver.recv() {
        let channel_id = packet.channel_id;
        
        // 准备数据
        let mut data_bytes = Vec::with_capacity(packet.data.len() * 3);
        for &sample in &packet.data {
            if std::mem::size_of_val(&sample) == 2 {
                // 16位数据：直接写入2字节
                data_bytes.extend_from_slice(&(sample as u16).to_le_bytes());
            } else {
                // 24位传输：写入3字节
                let sample_24bit = sample as u32;
                data_bytes.extend_from_slice(&[
                    ((sample_24bit >> 16) & 0xFF) as u8,
                    ((sample_24bit >> 8) & 0xFF) as u8,
                    (sample_24bit & 0xFF) as u8,
                ]);
            }
        }
        
        let bytes_written = if let Some(writer) = writers.get_mut(&channel_id) {
            // 动态mmap写入
            match writer.write_data(&data_bytes) {
                Ok(bytes) => bytes,
                Err(e) => {
                    eprintln!("通道 {} mmap写入失败: {}", channel_id, e);
                    // 移除失败的writer，后续使用缓冲模式
                    writers.remove(&channel_id);
                    fallback_buffers.insert(channel_id, data_bytes);
                    0
                }
            }
        } else {
            // 缓冲模式写入
            if let Some(buffer) = fallback_buffers.get_mut(&channel_id) {
                buffer.extend_from_slice(&data_bytes);
                
                // 批量写入
                if buffer.len() >= 300_000 {
                    // 这里需要文件句柄，简化处理
                    let filename = format!("ch{}_1msps_data.bin", channel_id);
                    let mut file = OpenOptions::new().append(true).open(&filename)?;
                    file.write_all(buffer)?;
                    let bytes = buffer.len();
                    buffer.clear();
                    bytes
                } else {
                    0
                }
            } else {
                0
            }
        };
        
        if bytes_written > 0 {
            stats.bytes_written.fetch_add(bytes_written as u64, Ordering::Relaxed);
        }
        
        // 定期同步
        if last_sync.elapsed() > MMAP_SYNC_INTERVAL {
            for writer in writers.values_mut() {
                if let Err(e) = writer.sync() {
                    eprintln!("同步失败: {}", e);
                }
            }
            last_sync = Instant::now();
        }
        
        // 定期刷新缓冲区
        if last_flush.elapsed() > flush_interval {
            for (ch_id, buffer) in fallback_buffers.iter_mut() {
                if !buffer.is_empty() {
                    let filename = format!("ch{}_1msps_data.bin", ch_id);
                    let mut file = OpenOptions::new().append(true).open(&filename)?;
                    file.write_all(buffer)?;
                    file.flush()?;
                    
                    stats.bytes_written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
                    buffer.clear();
                }
            }
            last_flush = Instant::now();
        }
    }
    
    // 最终处理
    for writer in writers.values_mut() {
        if let Err(e) = writer.finalize() {
            eprintln!("最终化写入器失败: {}", e);
        }
    }
    
    // 处理剩余缓冲区数据
    for (ch_id, buffer) in fallback_buffers.iter_mut() {
        if !buffer.is_empty() {
            let filename = format!("ch{}_1msps_data.bin", ch_id);
            let mut file = OpenOptions::new().append(true).open(&filename)?;
            file.write_all(buffer)?;
            file.flush()?;
            
            stats.bytes_written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        }
    }
    
    println!("高性能存储线程退出");
    Ok(())
}

// 针对24位传输的优化配置
const OPTIMIZED_BUFFER_SIZE: usize = 200_000;    // 增大缓冲区到200K samples
const WRITE_BATCH_SIZE: usize = 600_000;         // 600KB批量写入
const FLUSH_INTERVAL_MS: u64 = 100;              // 减少刷新间隔

// 优化的存储线程
fn optimized_storage_thread_24bit(
    data_receiver: mpsc::Receiver<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    let mut file_handles = std::collections::HashMap::new();
    let mut write_buffers: std::collections::HashMap<usize, Vec<u8>> = std::collections::HashMap::new();
    
    // 为24位传输优化缓冲区
    for i in 0..CHANNELS.len() {
        let filename = format!("ch{}_1msps_24bit_data.bin", i);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&filename)?;
        file_handles.insert(i, file);
        write_buffers.insert(i, Vec::with_capacity(WRITE_BATCH_SIZE));
    }
    
    let mut last_flush = Instant::now();
    let flush_interval = Duration::from_millis(FLUSH_INTERVAL_MS);
    
    while let Ok(packet) = data_receiver.recv() {
        let channel_id = packet.channel_id;
        
        // 24位数据处理：每个样本3字节
        let buffer = write_buffers.get_mut(&channel_id).unwrap();
        for &sample in &packet.data {
            // 假设sample是u32，包含18位有效数据
            let bytes = [
                ((sample >> 16) & 0xFF) as u8,
                ((sample >> 8) & 0xFF) as u8,
                (sample & 0xFF) as u8,
            ];
            buffer.extend_from_slice(&bytes);
        }
        
        // 更积极的批量写入策略
        if buffer.len() >= WRITE_BATCH_SIZE {
            let file = file_handles.get_mut(&channel_id).unwrap();
            file.write_all(buffer)?;
            
            stats.bytes_written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
            buffer.clear();
        }
        
        // 更频繁的刷新以避免数据积压
        if last_flush.elapsed() > flush_interval {
            for (ch_id, buffer) in write_buffers.iter_mut() {
                if !buffer.is_empty() {
                    let file = file_handles.get_mut(ch_id).unwrap();
                    file.write_all(buffer)?;
                    file.flush()?;
                    
                    stats.bytes_written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
                    buffer.clear();
                }
            }
            last_flush = Instant::now();
        }
    }
    
    Ok(())
}

// GPS数据结构 - 添加序列化方法
#[derive(Debug, Clone)]
#[repr(C, packed)] // 确保内存布局紧凑
struct GpsData {
    timestamp: f64,           // 8字节
    gps_time: f64,           // 8字节 (Option改为f64，NaN表示None)
    latitude: f64,           // 8字节
    longitude: f64,          // 8字节
    altitude: f64,           // 8字节
    speed: f64,              // 8字节
    heading: f64,            // 8字节
    satellites: u8,          // 1字节
    hdop: f32,              // 4字节
    fix_quality: u8,        // 1字节
    valid: u8,              // 1字节 (bool改为u8)
    // 总计: 63字节
}

impl GpsData {
    // 序列化为字节数组
    fn to_bytes(&self) -> [u8; 63] {
        let mut bytes = [0u8; 63];
        let mut offset = 0;
        
        // timestamp
        bytes[offset..offset+8].copy_from_slice(&self.timestamp.to_le_bytes());
        offset += 8;
        
        // gps_time (NaN表示None)
        let gps_time = self.gps_time.unwrap_or(f64::NAN);
        bytes[offset..offset+8].copy_from_slice(&gps_time.to_le_bytes());
        offset += 8;
        
        // latitude
        bytes[offset..offset+8].copy_from_slice(&self.latitude.to_le_bytes());
        offset += 8;
        
        // longitude
        bytes[offset..offset+8].copy_from_slice(&self.longitude.to_le_bytes());
        offset += 8;
        
        // altitude
        bytes[offset..offset+8].copy_from_slice(&self.altitude.to_le_bytes());
        offset += 8;
        
        // speed
        bytes[offset..offset+8].copy_from_slice(&self.speed.to_le_bytes());
        offset += 8;
        
        // heading
        bytes[offset..offset+8].copy_from_slice(&self.heading.to_le_bytes());
        offset += 8;
        
        // satellites
        bytes[offset] = self.satellites;
        offset += 1;
        
        // hdop
        bytes[offset..offset+4].copy_from_slice(&self.hdop.to_le_bytes());
        offset += 4;
        
        // fix_quality
        bytes[offset] = self.fix_quality;
        offset += 1;
        
        // valid
        bytes[offset] = if self.valid { 1 } else { 0 };
        
        bytes
    }
    
    // 从字节数组反序列化
    fn from_bytes(bytes: &[u8; 63]) -> Self {
        let mut offset = 0;
        
        let timestamp = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let gps_time_raw = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        let gps_time = if gps_time_raw.is_nan() { None } else { Some(gps_time_raw) };
        offset += 8;
        
        let latitude = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let longitude = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let altitude = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let speed = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let heading = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
        offset += 8;
        
        let satellites = bytes[offset];
        offset += 1;
        
        let hdop = f32::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3]
        ]);
        offset += 4;
        
        let fix_quality = bytes[offset];
        offset += 1;
        
        let valid = bytes[offset] == 1;
        
        Self {
            timestamp,
            gps_time,
            latitude,
            longitude,
            altitude,
            speed,
            heading,
            satellites,
            hdop,
            fix_quality,
            valid,
        }
    }
}

// GPS数据包也简化
#[derive(Debug)]
struct GpsPacket {
    data: GpsData,
    sequence: u64,  // 可选：如果需要序列号
}

impl GpsPacket {
    // 包含序列号的序列化（71字节）
    fn to_bytes_with_sequence(&self) -> [u8; 71] {
        let mut bytes = [0u8; 71];
        
        // 序列号 (8字节)
        bytes[0..8].copy_from_slice(&self.sequence.to_le_bytes());
        
        // GPS数据 (63字节)
        let gps_bytes = self.data.to_bytes();
        bytes[8..71].copy_from_slice(&gps_bytes);
        
        bytes
    }
    
    fn from_bytes_with_sequence(bytes: &[u8; 71]) -> Self {
        let sequence = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
            bytes[4], bytes[5], bytes[6], bytes[7]
        ]);
        
        let mut gps_bytes = [0u8; 63];
        gps_bytes.copy_from_slice(&bytes[8..71]);
        let data = GpsData::from_bytes(&gps_bytes);
        
        Self { data, sequence }
    }
}

// 模拟GPS数据生成器
struct MockGpsGenerator {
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
    fn new() -> Self {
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
    fn next_gps_data(&mut self) -> GpsData {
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
        self.current_speed += (rand::random::<f64>() - 0.5) * 10.0;
        self.current_speed = self.current_speed.max(0.0).min(120.0);
        
        self.current_heading += (rand::random::<f64>() - 0.5) * 20.0;
        self.current_heading = self.current_heading % 360.0;
        
        self.current_alt += (rand::random::<f64>() - 0.5) * 5.0;
        self.current_alt = self.current_alt.max(0.0).min(1000.0);
        
        // 模拟GPS精度变化
        let satellites = 8 + (rand::random::<f64>() * 4.0) as u8;
        let hdop = 0.8 + rand::random::<f32>() * 2.0;
        let fix_quality = if satellites >= 6 { 2 } else { 1 };
        
        self.sequence += 1;
        
        GpsData {
            timestamp,
            gps_time: Some(timestamp),
            latitude: self.current_lat + (rand::random::<f64>() - 0.5) * 0.0001, // 添加GPS噪声
            longitude: self.current_lon + (rand::random::<f64>() - 0.5) * 0.0001,
            altitude: self.current_alt,
            speed: self.current_speed,
            heading: self.current_heading,
            satellites,
            hdop,
            fix_quality,
            valid: true,
        }
    }
}

// 简化的GPS线程（采集+存储）
fn gps_thread(stats: Arc<PerformanceStats>) -> Result<()> {
    let test_mode = is_test_mode();
    
    if test_mode {
        println!("启动GPS采集+存储线程 (测试模式)...");
        
        let mut generator = MockGpsGenerator::new();
        let gps_interval = Duration::from_millis(1000); // 1Hz
        
        // 创建GPS文件
        let mut gps_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open("gps_data.bin")?;
        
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
    } else {
        println!("启动GPS采集+存储线程 (硬件模式)...");
        real_gps_acquisition(stats)?;
    }
    
    Ok(())
}

// 真实GPS实现
fn real_gps_acquisition(stats: Arc<PerformanceStats>) -> Result<()> {
    use std::io::{BufRead, BufReader};
    use serialport::SerialPort;
    
    // 打开串口GPS设备 (根据实际设备调整)
    let mut port = serialport::new("/dev/ttyUSB0", 9600)
        .timeout(Duration::from_millis(1000))
        .open()?;
    
    let mut reader = BufReader::new(port.try_clone()?);
    let mut gps_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open("gps_data.bin")?;
    
    let mut sequence = 0u64;
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(_) => {
                if let Some(gps_data) = parse_nmea_sentence(&line, sequence) {
                    let bytes = gps_data.to_bytes();
                    gps_file.write_all(&bytes)?;
                    stats.gps_packets.fetch_add(1, Ordering::Relaxed);
                    sequence += 1;
                }
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    
    Ok(())
}

// NMEA句子解析
fn parse_nmea_sentence(sentence: &str, sequence: u64) -> Option<GpsData> {
    if sentence.starts_with("$GPGGA") || sentence.starts_with("$GNGGA") {
        let parts: Vec<&str> = sentence.split(',').collect();
        if parts.len() >= 15 {
            // 解析GPGGA句子
            let lat = parse_coordinate(parts[2], parts[3])?;
            let lon = parse_coordinate(parts[4], parts[5])?;
            let alt = parts[9].parse().unwrap_or(0.0);
            let satellites = parts[7].parse().unwrap_or(0);
            let hdop = parts[8].parse().unwrap_or(99.9);
            let fix_quality = parts[6].parse().unwrap_or(0);
            
            Some(GpsData {
                timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                gps_time: Some(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()),
                latitude: lat,
                longitude: lon,
                altitude: alt,
                speed: 0.0, // GPGGA不包含速度
                heading: 0.0, // GPGGA不包含航向
                satellites,
                hdop,
                fix_quality,
                valid: fix_quality > 0,
            })
        } else {
            None
        }
    } else {
        None
    }
}

fn parse_coordinate(coord_str: &str, direction: &str) -> Option<f64> {
    if coord_str.is_empty() || direction.is_empty() {
        return None;
    }
    
    let coord: f64 = coord_str.parse().ok()?;
    let degrees = (coord / 100.0).floor();
    let minutes = coord - degrees * 100.0;
    let decimal_degrees = degrees + minutes / 60.0;
    
    match direction {
        "S" | "W" => Some(-decimal_degrees),
        "N" | "E" => Some(decimal_degrees),
        _ => None,
    }
}

// 性能监控线程（增强版）
fn performance_monitor_thread(stats: Arc<PerformanceStats>) {
    let mut last_samples = 0u64;
    let mut last_time = Instant::now();
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(5));
        
        let current_samples = stats.samples_collected.load(Ordering::Relaxed);
        let current_time = Instant::now();
        let elapsed = current_time.duration_since(last_time).as_secs_f64();
        
        let samples_per_sec = (current_samples - last_samples) as f64 / elapsed;
        let total_msps = samples_per_sec / 1_000_000.0;
        let per_channel_msps = total_msps / CHANNELS.len() as f64;
        
        println!(
            "PWM采集状态 - 总采样率: {:.2} MSPS, 每通道: {:.2} MSPS, 总计: {} M samples",
            total_msps,
            per_channel_msps,
            current_samples / 1_000_000
        );
        
        stats.report();
        
        // 检查采样率是否达标
        if per_channel_msps < 0.95 {
            eprintln!("警告: 采样率低于预期 ({:.2} < 1.0 MSPS)", per_channel_msps);
        }
        
        last_samples = current_samples;
        last_time = current_time;
    }
}

fn main() -> Result<()> {
    let test_mode = is_test_mode();
    
    if test_mode {
        println!("🧪 启动AD7982三通道1MSPS + GPS采集系统 (测试模式)...");
        println!("   - 模拟3通道ADC数据生成");
        println!("   - 模拟GPS轨迹生成");
        println!("   - 真实性能测试");
    } else {
        println!("🔧 启动AD7982三通道1MSPS + GPS采集系统 (硬件模式)...");
    }
    
    // 创建通道
    let (data_sender, data_receiver) = mpsc::channel();
    let (gps_sender, gps_receiver) = mpsc::channel();
    
    let stats = Arc::new(PerformanceStats::new());
    
    // 启动GPS线程（采集+存储）
    let stats_clone = stats.clone();
    let _gps_handle = thread::spawn(move || {
        if let Err(e) = gps_thread(stats_clone) {
            eprintln!("GPS线程错误: {}", e);
        }
    });
    
    // 启动ADC存储线程
    let stats_clone = stats.clone();
    let _storage_handle = thread::spawn(move || {
        if let Err(e) = high_performance_storage_thread(data_receiver, stats_clone) {
            eprintln!("ADC存储线程错误: {}", e);
        }
    });
    
    // 启动ADC采集线程
    for (i, dev_name) in CHANNELS.iter().enumerate() {
        let dev_name = dev_name.to_string();
        let sender = data_sender.clone();
        let stats_clone = stats.clone();
        
        thread::spawn(move || {
            if test_mode {
                if let Err(e) = mock_adc_acquisition_thread(i, dev_name, sender, stats_clone) {
                    eprintln!("模拟ADC通道 {} 采集线程错误: {}", i, e);
                }
            } else {
                let ctx = Context::create().unwrap();
                if let Err(e) = pwm_driven_acquisition_thread(i, dev_name, ctx, sender, stats_clone) {
                    eprintln!("通道 {} 采集线程错误: {}", i, e);
                }
            }
        });
    }
    
    // 等待线程启动
    std::thread::sleep(Duration::from_millis(500));
    
    if test_mode {
        println!("🚀 模拟采集已启动，按Ctrl+C停止...");
        println!("📊 将生成以下测试文件:");
        println!("   - ch0_1msps_data.bin (1kHz正弦波)");
        println!("   - ch1_1msps_data.bin (5kHz正弦波)");
        println!("   - ch2_1msps_data.bin (10kHz正弦波)");
        println!("   - gps_data.bin (北京移动轨迹)");
    } else {
        // 真实硬件模式的PWM配置
        let pwm_controller = PWMController::new(SAMPLES_PER_SECOND);
        pwm_controller.setup_all_channels()?;
        pwm_controller.enable_all_channels()?;
        println!("🔧 PWM硬件定时采集已启动，按Ctrl+C停止...");
    }
    
    // 性能监控循环
    performance_monitor_thread(stats);
    
    println!("系统已安全退出");
    Ok(())
} 
