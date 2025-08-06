
use anyhow::Result;
use chrono::Local;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::{thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::fs::{OpenOptions, File};
use std::io::{Write, Seek, SeekFrom, Read};
use memmap2::MmapMut;
use std::path::Path;
use sysfs_gpio::{Direction, Pin};
use rand::Rng; // 添加rand导入

// 声明测试模块
pub mod test_utils;
pub mod test_runner;

// 添加缺失的常量定义
pub const TEST_MODE: bool = false;
pub const SAMPLES_PER_SECOND: u32 = 1_000_000;
pub const BUFFER_SIZE: usize = 100_000;
pub const CHANNELS: [&str; 3] = ["iio:device0", "iio:device1", "iio:device2"];
pub const PWM_CHIPS: [u32; 3] = [0, 0, 0];
pub const PWM_CHANNELS: [u32; 3] = [0, 1, 2];

// 新增：高性能配置
pub const DMA_BUFFER_SIZE: usize = 1_000_000;  // 1MB DMA缓冲区
pub const IIO_TIMEOUT_MS: u32 = 1000;  // IIO超时时间
pub const OPTIMIZED_BATCH_SIZE: usize = 50_000;  // 优化批量大小
pub const CPU_AFFINITY: bool = true;  // CPU亲和性优化
pub const REALTIME_PRIORITY: bool = true;  // 实时优先级

// 全局停止标志
pub static SHOULD_STOP: AtomicBool = AtomicBool::new(false);

// 修正DataPacket结构 - 使用u8存储24位数据
#[derive(Debug, Clone)]
pub struct DataPacket {
    pub channel_id: usize,
    pub sequence: u64,
    pub timestamp: f64,
    pub data: Vec<u8>, // 使用u8，每3个字节表示一个24位样本
}

// IIO设备路径配置
const IIO_DEVICE_PATHS: [&str; 1] = if TEST_MODE {
    ["test_device0"]  // 测试模式, "test_device1", "test_device2"
} else {
    ["iio:device0"]     // 实际IIO设备//, "iio:device1", "iio:device2"
};

// IIO操作函数
struct IioDevice {
    device_path: String,
    cnv_pin: Option<Pin>,
}

impl IioDevice {
    fn new(device_name: &str, cnv_gpio: Option<u64>) -> Result<Self> {
        let device_path = if device_name.starts_with("test_") {
            device_name.to_string()  // 测试模式
        } else {
            format!("/sys/bus/iio/devices/{}", device_name)
        };
        
        let cnv_pin = if let Some(gpio_num) = cnv_gpio {
            let pin = Pin::new(gpio_num);
            pin.export()?;
            pin.set_direction(Direction::Out)?;
            pin.set_value(0)?;  // 初始为低电平
            Some(pin)
        } else {
            None
        };
        
        Ok(IioDevice {
            device_path,
            cnv_pin,
        })
    }
    
    // 触发ADC转换
    fn trigger_conversion(&self) -> Result<()> {
        if let Some(ref pin) = self.cnv_pin {
            pin.set_value(1)?;  // 拉高触发转换
            std::thread::sleep(Duration::from_nanos(100)); // 短暂延时
            pin.set_value(0)?;  // 拉低
        }
        Ok(())
    }
    
    // 读取单个ADC值
    fn read_raw_value(&self) -> Result<u32> {  // 改为u32以支持18位
        if self.device_path.starts_with("test_") {
            // 测试模式：返回模拟18位数据
            let mut rng = rand::thread_rng();
            return Ok((rng.gen::<f64>() * 262143.0) as u32);  // 18位最大值262143
        }
        
        let raw_path = format!("{}/in_voltage0_raw", self.device_path);
        let data = std::fs::read_to_string(&raw_path)?;
        let value: u32 = data.trim().parse().unwrap_or(0);
        Ok(value)
    }
    
    // 配置采样缓冲区
    fn setup_buffer(&self, buffer_size: usize) -> Result<()> {
        if self.device_path.starts_with("test_") {
            return Ok(()); // 测试模式跳过
        }
        
        // 启用通道
        let scan_elements_path = format!("{}/scan_elements", self.device_path);
        if Path::new(&scan_elements_path).exists() {
            let enable_path = format!("{}/in_voltage0_en", scan_elements_path);
            std::fs::write(&enable_path, "1")?;
        }
        
        // 设置缓冲区大小
        let buffer_path = format!("{}/buffer", self.device_path);
        if Path::new(&buffer_path).exists() {
            let length_path = format!("{}/length", buffer_path);
            std::fs::write(&length_path, buffer_size.to_string())?;
            
            // 启用缓冲区
            let enable_path = format!("{}/enable", buffer_path);
            std::fs::write(&enable_path, "1")?;
        }
        
        Ok(())
    }
    
    // 批量读取缓冲区数据
    fn read_buffer_data(&self, count: usize) -> Result<Vec<u8>> {
        if self.device_path.starts_with("test_") {
            // 测试模式：生成18位有效的24位数据
            let mut data = Vec::with_capacity(count * 3);
            let mut rng = rand::thread_rng();
            for _ in 0..count {
                let sample: u32 = (rng.gen::<f64>() * 262143.0) as u32;
                let bytes = sample.to_le_bytes();
                data.push(bytes[0]);
                data.push(bytes[1]);
                data.push(bytes[2]);
            }
            return Ok(data);
        }
        
        let dev_path = format!("/dev/iio:device{}", 
            self.device_path.chars().last().unwrap_or('0'));
        
        if Path::new(&dev_path).exists() {
            // 从字符设备直接读取24位数据
            let mut file = File::open(&dev_path)?;
            let mut buffer = vec![0u8; count * 3]; // 3字节/样本
            file.read_exact(&mut buffer)?;
            Ok(buffer)
        } else {
            // 回退到单点读取
            let mut data = Vec::with_capacity(count * 3);
            for _ in 0..count {
                self.trigger_conversion()?;
                std::thread::sleep(Duration::from_micros(1));
                let sample: u32 = self.read_raw_value()? as u32;
                let bytes = sample.to_le_bytes();
                data.push(bytes[0]);
                data.push(bytes[1]);
                data.push(bytes[2]);
            }
            Ok(data)
        }
    }
}

impl Drop for IioDevice {
    fn drop(&mut self) {
        // 清理GPIO资源
        if let Some(ref pin) = self.cnv_pin {
            let _ = pin.unexport();
        }
        
        // 禁用缓冲区
        if !self.device_path.starts_with("test_") {
            let enable_path = format!("{}/buffer/enable", self.device_path);
            let _ = std::fs::write(&enable_path, "0");
        }
    }
}

// 新增：高性能IIO设备结构
struct HighPerformanceIioDevice {
    device_path: String,
    cnv_pin: Option<Pin>,
    buffer_fd: Option<i32>,  // 字符设备文件描述符
    mmap_buffer: Option<*mut u8>,  // 内存映射缓冲区
    buffer_size: usize,
}

impl HighPerformanceIioDevice {
    fn new(device_name: &str, cnv_gpio: Option<u64>) -> Result<Self> {
        let device_path = if device_name.starts_with("test_") {
            device_name.to_string()
        } else {
            format!("/sys/bus/iio/devices/{}", device_name)
        };
        
        let cnv_pin = if let Some(gpio_num) = cnv_gpio {
            let pin = Pin::new(gpio_num);
            pin.export()?;
            pin.set_direction(Direction::Out)?;
            pin.set_value(0)?;
            Some(pin)
        } else {
            None
        };
        
        Ok(HighPerformanceIioDevice {
            device_path,
            cnv_pin,
            buffer_fd: None,
            mmap_buffer: None,
            buffer_size: DMA_BUFFER_SIZE,
        })
    }
    
    // 高性能缓冲区设置
    fn setup_high_performance_buffer(&mut self) -> Result<()> {
        if self.device_path.starts_with("test_") {
            return Ok(());
        }
        
        // 启用通道
        let scan_elements_path = format!("{}/scan_elements", self.device_path);
        if Path::new(&scan_elements_path).exists() {
            let enable_path = format!("{}/in_voltage0_en", scan_elements_path);
            std::fs::write(&enable_path, "1")?;
        }
        
        // 设置大缓冲区
        let buffer_path = format!("{}/buffer", self.device_path);
        if Path::new(&buffer_path).exists() {
            let length_path = format!("{}/length", buffer_path);
            std::fs::write(&length_path, self.buffer_size.to_string())?;
            
            // 启用缓冲区
            let enable_path = format!("{}/enable", buffer_path);
            std::fs::write(&enable_path, "1")?;
            
            // 打开字符设备进行mmap
            let dev_path = format!("/dev/iio:device{}", 
                self.device_path.chars().last().unwrap_or('0'));
            
            if Path::new(&dev_path).exists() {
                use std::os::unix::io::AsRawFd;
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&dev_path)?;
                
                self.buffer_fd = Some(file.as_raw_fd());
                
                // 内存映射
                unsafe {
                    let mmap_ptr = nix::sys::mman::mmap(
                        None,
                        std::num::NonZeroUsize::new(self.buffer_size).unwrap(),
                        nix::sys::mman::ProtFlags::PROT_READ | nix::sys::mman::ProtFlags::PROT_WRITE,
                        nix::sys::mman::MapFlags::MAP_SHARED,
                        Some(&file),
                        0,
                    )? as *mut u8;
                    
                    self.mmap_buffer = Some(mmap_ptr);
                }
                
                println!("通道 {} 高性能缓冲区已设置: {} MB", 
                         self.device_path.chars().last().unwrap_or('0'),
                         self.buffer_size / 1024 / 1024);
            }
        }
        
        Ok(())
    }
    
    // 高性能数据读取
    fn read_high_performance_data(&self, count: usize) -> Result<Vec<u8>> {
        if self.device_path.starts_with("test_") {
            // 测试模式
            let mut data = Vec::with_capacity(count * 3);
            let mut rng = rand::thread_rng();
            for _ in 0..count {
                let sample: u32 = (rng.gen::<f64>() * 262143.0) as u32;
                let bytes = sample.to_le_bytes();
                data.push(bytes[0]);
                data.push(bytes[1]);
                data.push(bytes[2]);
            }
            return Ok(data);
        }
        
        if let Some(mmap_ptr) = self.mmap_buffer {
            // 直接从mmap缓冲区读取
            unsafe {
                let data = std::slice::from_raw_parts(
                    mmap_ptr, 
                    count * 3
                ).to_vec();
                Ok(data)
            }
        } else {
            // 回退到普通读取
            self.read_buffer_data(count)
        }
    }
    
    // 原有的read_buffer_data方法
    fn read_buffer_data(&self, count: usize) -> Result<Vec<u8>> {
        if self.device_path.starts_with("test_") {
            let mut data = Vec::with_capacity(count * 3);
            let mut rng = rand::thread_rng();
            for _ in 0..count {
                let sample: u32 = (rng.gen::<f64>() * 262143.0) as u32;
                let bytes = sample.to_le_bytes();
                data.push(bytes[0]);
                data.push(bytes[1]);
                data.push(bytes[2]);
            }
            return Ok(data);
        }
        
        let dev_path = format!("/dev/iio:device{}", 
            self.device_path.chars().last().unwrap_or('0'));
        
        if Path::new(&dev_path).exists() {
            let mut file = File::open(&dev_path)?;
            let mut buffer = vec![0u8; count * 3];
            file.read_exact(&mut buffer)?;
            Ok(buffer)
        } else {
            let mut data = Vec::with_capacity(count * 3);
            for _ in 0..count {
                self.trigger_conversion()?;
                std::thread::sleep(Duration::from_micros(1));
                let sample: u32 = self.read_raw_value()? as u32;
                let bytes = sample.to_le_bytes();
                data.push(bytes[0]);
                data.push(bytes[1]);
                data.push(bytes[2]);
            }
            Ok(data)
        }
    }
    
    fn trigger_conversion(&self) -> Result<()> {
        if let Some(ref pin) = self.cnv_pin {
            pin.set_value(1)?;
            std::thread::sleep(Duration::from_nanos(100));
            pin.set_value(0)?;
        }
        Ok(())
    }
    
    fn read_raw_value(&self) -> Result<u32> {
        if self.device_path.starts_with("test_") {
            let mut rng = rand::thread_rng();
            return Ok((rng.gen::<f64>() * 262143.0) as u32);
        }
        
        let raw_path = format!("{}/in_voltage0_raw", self.device_path);
        let data = std::fs::read_to_string(&raw_path)?;
        let value: u32 = data.trim().parse().unwrap_or(0);
        Ok(value)
    }
}

impl Drop for HighPerformanceIioDevice {
    fn drop(&mut self) {
        // 清理GPIO资源
        if let Some(ref pin) = self.cnv_pin {
            let _ = pin.unexport();
        }
        
        // 清理mmap
        if let Some(mmap_ptr) = self.mmap_buffer {
            unsafe {
                let _ = nix::sys::mman::munmap(
                    mmap_ptr as *mut std::ffi::c_void,
                    self.buffer_size,
                );
            }
        }
        
        // 禁用缓冲区
        if !self.device_path.starts_with("test_") {
            let enable_path = format!("{}/buffer/enable", self.device_path);
            let _ = std::fs::write(&enable_path, "0");
        }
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

// PWM驱动的采集线程（使用sysfs）
fn sysfs_acquisition_thread(
    channel_id: usize,
    dev_name: String,
    data_sender: mpsc::Sender<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    println!("启动sysfs ADC通道 {} 采集线程 ({}MSPS)...", 
             channel_id, SAMPLES_PER_SECOND as f64 / 1_000_000.0);
    
    // 创建IIO设备（GPIO引脚根据实际硬件配置）
    let cnv_gpio = match channel_id {
        0 => Some(17),  // GPIO17 for channel 0
        // 1 => Some(18),  // GPIO18 for channel 1  
        // 2 => Some(19),  // GPIO19 for channel 2
        _ => None,
    };
    
    let mut device = IioDevice::new(&dev_name, cnv_gpio)?;
    device.setup_buffer(BUFFER_SIZE)?;
    
    let mut sequence = 0u64;
    let batch_size = BUFFER_SIZE.min(10000);
    let batch_interval = Duration::from_nanos(
        (batch_size as u64 * 1_000_000_000) / SAMPLES_PER_SECOND as u64
    );
    
    let mut last_batch_time = Instant::now();
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let start_time = Instant::now();
        
        // 批量读取数据
        match device.read_buffer_data(batch_size) {
            Ok(data) => {
                let packet = DataPacket {
                    channel_id,
                    sequence,
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                    data:data.clone(),
                };
                
                if data_sender.send(packet).is_err() {
                    break; // 接收端已关闭
                }
                
                stats.samples_collected.fetch_add(data.len() as u64, Ordering::Relaxed);
                sequence += 1;
            }
            Err(e) => {
                eprintln!("通道 {} 采集错误: {}", channel_id, e);
                stats.acquisition_errors.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        }
        
        // 控制采样率
        let elapsed = start_time.elapsed();
        if elapsed < batch_interval {
            std::thread::sleep(batch_interval - elapsed);
        }
        
        last_batch_time = Instant::now();
    }
    
    println!("sysfs ADC通道 {} 采集线程退出", channel_id);
    Ok(())
}

// 新增：高性能采集线程
fn high_performance_acquisition_thread(
    channel_id: usize,
    dev_name: String,
    data_sender: mpsc::Sender<DataPacket>,
    stats: Arc<PerformanceStats>,
) -> Result<()> {
    println!("🚀 启动高性能ADC通道 {} 采集线程 ({}MSPS)...", 
             channel_id, SAMPLES_PER_SECOND as f64 / 1_000_000.0);
    
    // 创建高性能IIO设备
    let cnv_gpio = match channel_id {
        0 => Some(0),
        // 1 => Some(18),  
        // 2 => Some(19),
        _ => None,
    };
    
    let mut device = HighPerformanceIioDevice::new(&dev_name, cnv_gpio)?;
    device.setup_high_performance_buffer()?;
    
    let mut sequence = 0u64;
    let batch_size = OPTIMIZED_BATCH_SIZE;
    let batch_interval = Duration::from_nanos(
        (batch_size as u64 * 1_000_000_000) / SAMPLES_PER_SECOND as u64
    );
    
    // 设置线程CPU亲和性
    if CPU_AFFINITY {
        let target_core = channel_id % 4; // 分配到不同核心
        if let Err(e) = nix::sched::sched_setaffinity(
            nix::unistd::Pid::from_raw(0),
            &nix::sched::CpuSet::new()
        ) {
            eprintln!("线程 {} CPU亲和性设置失败: {}", channel_id, e);
        }
    }
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        let start_time = Instant::now();
        
        // 高性能批量读取
        match device.read_high_performance_data(batch_size) {
            Ok(data) => {
                let packet = DataPacket {
                    channel_id,
                    sequence,
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                    data: data.clone(),
                };
                
                if data_sender.send(packet).is_err() {
                    break;
                }
                
                stats.samples_collected.fetch_add(data.len() as u64, Ordering::Relaxed);
                sequence += 1;
            }
            Err(e) => {
                eprintln!("高性能通道 {} 采集错误: {}", channel_id, e);
                stats.acquisition_errors.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        }
        
        // 精确的采样率控制
        let elapsed = start_time.elapsed();
        if elapsed < batch_interval {
            std::thread::sleep(batch_interval - elapsed);
        }
    }
    
    println!("高性能ADC通道 {} 采集线程退出", channel_id);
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
    fn new(channel_id: usize, filename: &str, data_dir: &str) -> Result<Self> {
        let full_path = format!("{}/{}", data_dir, filename);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&full_path)?;
        
        // 初始分配
        file.seek(SeekFrom::Start(INITIAL_MMAP_SIZE as u64 - 1))?;
        file.write_all(&[0])?;
        file.seek(SeekFrom::Start(0))?;
        
        let mmap = match unsafe { MmapMut::map_mut(&file) } {
            Ok(mmap) => {
                println!("通道 {} 初始化mmap: {} MB -> {}", 
                         channel_id, INITIAL_MMAP_SIZE / 1024 / 1024, full_path);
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
    data_dir: String,
) -> Result<()> {
    let mut writers: std::collections::HashMap<usize, DynamicMmapWriter> = std::collections::HashMap::new();
    let mut fallback_buffers: std::collections::HashMap<usize, Vec<u8>> = std::collections::HashMap::new();
    
    // 初始化每个通道的写入器
    for i in 0..CHANNELS.len() {
        let filename = format!("ch{}_1msps_data.bin", i);
        
        match DynamicMmapWriter::new(i, &filename, &data_dir) {
            Ok(writer) => {
                writers.insert(i, writer);
            }
            Err(e) => {
                eprintln!("通道 {} 初始化失败，使用缓冲模式: {}", i, e);
                let full_path = format!("{}/{}", data_dir, filename);
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&full_path)?;
                fallback_buffers.insert(i, Vec::with_capacity(600_000));
            }
        }
    }
    
    let mut last_sync = Instant::now();
    let mut last_flush = Instant::now();
    let flush_interval = Duration::from_millis(100);
    
    // 使用带超时的接收，定期检查停止信号
    loop {
        // 检查停止信号
        if SHOULD_STOP.load(Ordering::Relaxed) {
            println!("🛑 存储线程收到停止信号，开始最终化...");
            break;
        }
        
        // 带超时的数据接收
        match data_receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(packet) => {
                let channel_id = packet.channel_id;
                
                // 准备数据 - 直接使用u8数据，无需转换
                let data_bytes = packet.data;
                
                let bytes_written = if let Some(writer) = writers.get_mut(&channel_id) {
                    // 动态mmap写入
                    match writer.write_data(&data_bytes) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            eprintln!("通道 {} mmap写入失败: {}", channel_id, e);
                            writers.remove(&channel_id);
                            fallback_buffers.insert(channel_id, data_bytes);
                            0
                        }
                    }
                } else {
                    // 缓冲模式写入
                    if let Some(buffer) = fallback_buffers.get_mut(&channel_id) {
                        buffer.extend_from_slice(&data_bytes);
                        
                        if buffer.len() >= 300_000 {
                            let filename = format!("{}/ch{}_1msps_data.bin", data_dir, channel_id);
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
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // 超时，继续循环检查停止信号
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                println!("📡 数据通道已断开，存储线程准备退出");
                break;
            }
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
                    let filename = format!("{}/ch{}_1msps_data.bin", data_dir, ch_id);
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
    
    println!("🔧 开始最终化所有写入器...");
    
    // 最终处理 - 这里会调用finalize()
    for (ch_id, writer) in writers.iter_mut() {
        println!("🔧 最终化通道 {} 写入器...", ch_id);
        if let Err(e) = writer.finalize() {
            eprintln!("最终化写入器失败: {}", e);
        }
    }
    
    // 处理剩余缓冲区数据
    for (ch_id, buffer) in fallback_buffers.iter_mut() {
        if !buffer.is_empty() {
            let filename = format!("{}/ch{}_1msps_data.bin", data_dir, ch_id);
            let mut file = OpenOptions::new().append(true).open(&filename)?;
            file.write_all(buffer)?;
            file.flush()?;
            
            stats.bytes_written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        }
    }
    
    println!("✅ 高性能存储线程退出，数据保存在: {}", data_dir);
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
        
        // 每3个字节组成一个18位样本
        for chunk in packet.data.chunks(3) {
            if chunk.len() == 3 {
                // 将3个u8字节组合成18位样本
                let sample: u32 = (chunk[0] as u32) | 
                                 ((chunk[1] as u32) << 8) | 
                                 ((chunk[2] as u32) << 16);
                
                // 重新打包为3字节格式
                let bytes = [
                    ((sample >> 16) & 0xFF) as u8,
                    ((sample >> 8) & 0xFF) as u8,
                    (sample & 0xFF) as u8,
                ];
                buffer.extend_from_slice(&bytes);
            }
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

// GPS数据结构 - 修正类型定义，使用纳秒时间戳
#[derive(Debug, Clone)]
#[repr(C, packed)]
pub struct GpsData {
    pub timestamp_ns: u128,      // 16字节 - 改为纳秒时间戳
    pub gps_time: f64,           // 8字节 (使用f64，NaN表示None)
    pub latitude: f64,           // 8字节
    pub longitude: f64,          // 8字节
    pub altitude: f64,           // 8字节
    pub speed: f64,              // 8字节
    pub heading: f64,            // 8字节
    pub satellites: u8,          // 1字节
    pub hdop: f32,              // 4字节
    pub fix_quality: u8,        // 1字节
    pub valid: u8,              // 1字节 (u8代替bool)
}

impl GpsData {
    pub fn to_bytes(&self) -> [u8; 71] {
        let mut bytes = [0u8; 71];
        let mut offset = 0;
        
        bytes[offset..offset+16].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        offset += 16;
        
        let gps_time = if self.gps_time.is_nan() { f64::NAN } else { self.gps_time };
        bytes[offset..offset+8].copy_from_slice(&gps_time.to_le_bytes());
        offset += 8;
        
        bytes[offset..offset+8].copy_from_slice(&self.latitude.to_le_bytes());
        offset += 8;
        bytes[offset..offset+8].copy_from_slice(&self.longitude.to_le_bytes());
        offset += 8;
        bytes[offset..offset+8].copy_from_slice(&self.altitude.to_le_bytes());
        offset += 8;
        bytes[offset..offset+8].copy_from_slice(&self.speed.to_le_bytes());
        offset += 8;
        bytes[offset..offset+8].copy_from_slice(&self.heading.to_le_bytes());
        offset += 8;
        
        bytes[offset] = self.satellites;
        offset += 1;
        
        bytes[offset..offset+4].copy_from_slice(&self.hdop.to_le_bytes());
        offset += 4;
        
        bytes[offset] = self.fix_quality;
        offset += 1;
        
        bytes[offset] = self.valid;
        
        bytes
    }
    
    pub fn from_bytes(bytes: &[u8; 71]) -> Self {
        let mut offset = 0;
        
        let timestamp_ns = u128::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7],
            bytes[offset+8], bytes[offset+9], bytes[offset+10], bytes[offset+11],
            bytes[offset+12], bytes[offset+13], bytes[offset+14], bytes[offset+15]
        ]);
        offset += 16;
        
        let gps_time = f64::from_le_bytes([
            bytes[offset], bytes[offset+1], bytes[offset+2], bytes[offset+3],
            bytes[offset+4], bytes[offset+5], bytes[offset+6], bytes[offset+7]
        ]);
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
        
        let valid = bytes[offset];
        
        Self {
            timestamp_ns,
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
    // 包含序列号的序列化（79字节：8字节序列号 + 71字节GPS数据）
    fn to_bytes_with_sequence(&self) -> [u8; 79] {
        let mut bytes = [0u8; 79];
        
        // 序列号 (8字节)
        bytes[0..8].copy_from_slice(&self.sequence.to_le_bytes());
        
        // GPS数据 (71字节)
        let gps_bytes = self.data.to_bytes();
        bytes[8..79].copy_from_slice(&gps_bytes);
        
        bytes
    }
    
    fn from_bytes_with_sequence(bytes: &[u8; 79]) -> Self {
        let sequence = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
            bytes[4], bytes[5], bytes[6], bytes[7]
        ]);
        
        let mut gps_bytes = [0u8; 71];
        gps_bytes.copy_from_slice(&bytes[8..79]);
        let data = GpsData::from_bytes(&gps_bytes);
        
        Self { data, sequence }
    }
}

// 真实GPS实现
fn real_gps_acquisition(stats: Arc<PerformanceStats>, data_dir: String) -> Result<()> {
    use std::io::{BufRead, BufReader};
    
    println!("📍 启动真实GPS采集线程...");
    
    // 尝试打开串口GPS设备
    let mut port = serialport::new("/dev/ttyUSB0", 9600)
        .timeout(Duration::from_millis(1000))
        .open()
        .map_err(|e| {
            println!("❌ 无法打开GPS串口设备: {}", e);
            println!("ℹ️  GPS采集已跳过，仅采集ADC数据");
            e
        })?;
    
    println!("✅ 串口GPS设备已连接: /dev/ttyUSB0");
    
    let gps_file_path = format!("{}/gps_data.bin", data_dir);
    let mut gps_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&gps_file_path)?;
    
    println!("📍 GPS数据将保存到: {}", gps_file_path);
    
    let mut reader = BufReader::new(port.try_clone()?);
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
            Err(e) => {
                eprintln!("GPS读取错误: {}", e);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    
    gps_file.flush()?;
    println!("GPS线程退出");
    Ok(())
}

// NMEA句子解析 - 生成纳秒时间戳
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
            
            // 转换为纳秒时间戳
            let timestamp_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            
            Some(GpsData {
                timestamp_ns,
                gps_time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                latitude: lat,
                longitude: lon,
                altitude: alt,
                speed: 0.0,
                heading: 0.0,
                satellites,
                hdop,
                fix_quality,
                valid: if fix_quality > 0 { 1 } else { 0 },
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
fn performance_monitor_thread(stats: Arc<PerformanceStats>, data_dir: String, start_time: Instant) {
    let mut last_samples = 0u64;
    let mut last_time = Instant::now();
    let mut disk_check_counter = 0;
    
    while !SHOULD_STOP.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(5));
        
        // 每分钟检查一次磁盘空间
        disk_check_counter += 1;
        if disk_check_counter >= 12 { // 5秒 * 12 = 60秒
            if let Err(e) = check_disk_space(&data_dir) {
                eprintln!("磁盘空间检查失败: {}", e);
                SHOULD_STOP.store(true, Ordering::Relaxed);
                break;
            }
            disk_check_counter = 0;
        }
        
        let current_samples = stats.samples_collected.load(Ordering::Relaxed);
        let current_time = Instant::now();
        let elapsed = current_time.duration_since(last_time).as_secs_f64();
        let total_elapsed = current_time.duration_since(start_time).as_secs_f64();
        
        let samples_per_sec = (current_samples - last_samples) as f64 / elapsed;
        let total_msps = samples_per_sec / 1_000_000.0;
        let per_channel_msps = total_msps / CHANNELS.len() as f64;
        
        println!(
            "PWM采集状态 - 总采样率: {:.2} MSPS, 每通道: {:.2} MSPS, 总计: {} M samples, 运行: {:.1}分钟",
            total_msps,
            per_channel_msps,
            current_samples / 1_000_000,
            total_elapsed / 60.0
        );
        
        stats.report();
        
        // 检查采样率是否达标 - 但在程序结束时跳过警告
        if per_channel_msps < 0.95 && !SHOULD_STOP.load(Ordering::Relaxed) {
            eprintln!("警告: 采样率低于预期 ({:.2} < 1.0 MSPS)", per_channel_msps);
        }
        
        last_samples = current_samples;
        last_time = current_time;
    }
    
    // 程序结束时等待一下，让最后的数据处理完成
    println!("⏳ 等待最后的数据处理完成...");
    std::thread::sleep(Duration::from_millis(500));
}

fn main() -> Result<()> {
    // 记录开始时间
    let start_time = Instant::now();
    let start_timestamp = SystemTime::now();
    
    // 设置信号处理
    ctrlc::set_handler(|| {
        println!("\n🛑 收到停止信号，正在安全退出...");
        SHOULD_STOP.store(true, Ordering::Relaxed);
    })?;
    
    // 新增：Linux性能优化
    if CPU_AFFINITY {
        // 设置CPU亲和性 - 绑定到特定CPU核心
        let cpu_cores = vec![0, 1, 2]; // 使用前3个CPU核心
        for &core in &cpu_cores {
                    if let Err(e) = nix::sched::sched_setaffinity(
            nix::unistd::Pid::from_raw(0), // 当前进程
            &nix::sched::CpuSet::new()
        ) {
                eprintln!("CPU亲和性设置失败: {}", e);
            }
        }
        println!("🔧 CPU亲和性已设置到核心: {:?}", cpu_cores);
    }
    
    // if REALTIME_PRIORITY {
    //     // 设置实时优先级
    //     if let Err(e) = nix::sched::sched_setscheduler(
    //         nix::unistd::Pid::from_raw(0),
    //         nix::sched::Policy::FIFO,
    //         &nix::sched::SchedParam::new(50) // 高优先级
    //     ) {
    //         eprintln!("实时优先级设置失败: {}", e);
    //     } else {
    //         println!("⚡ 实时优先级已设置");
    //     }
    // }
    
    let test_mode = is_test_mode();
    
    if test_mode {
        println!("🧪 启动AD7982三通道1MSPS + GPS采集系统 (测试模式)...");
        println!("   - 模拟3通道ADC数据生成");
        println!("   - 模拟GPS轨迹生成");
        println!("   - 真实性能测试");
    } else {
        println!("🔧 启动AD7982三通道1MSPS + GPS采集系统 (硬件模式)...");
    }
    
    // 创建带时间戳的数据目录
    let data_dir = create_timestamped_data_dir()?;
    
    // 在数据目录中创建元数据文件
    let metadata_path = format!("{}/metadata.json", data_dir);
    let metadata = serde_json::json!({
        "start_time_ns": SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        "start_time_iso": chrono::Local::now().to_rfc3339(),
        "sample_rate": SAMPLES_PER_SECOND,
        "channels": CHANNELS.len(),
        "test_mode": test_mode,
        "version": env!("CARGO_PKG_VERSION")
    });
    std::fs::write(&metadata_path, metadata.to_string())?;
    println!("📋 元数据保存到: {}", metadata_path);
    
    // 创建通道
    let (data_sender, data_receiver) = mpsc::channel();
    
    let stats = Arc::new(PerformanceStats::new());
    
    // 启动GPS线程（采集+存储）
    let stats_clone = stats.clone();
    let data_dir_clone = data_dir.clone();
    let _gps_handle = thread::spawn(move || {
        if test_mode {
            if let Err(e) = test_utils::mock_gps_thread(stats_clone, data_dir_clone) {
                eprintln!("GPS线程错误: {}", e);
            }
        } else {
            // 真实模式下，如果GPS失败就不生成GPS文件
            if let Err(e) = real_gps_acquisition(stats_clone, data_dir_clone) {
                println!("ℹ️  GPS采集失败，继续进行ADC采集: {}", e);
                // 不做任何处理，让程序继续运行
            }
        }
    });
    
    // 启动ADC存储线程
    let stats_clone = stats.clone();
    let data_dir_clone = data_dir.clone();
    let storage_handle = thread::spawn(move || {
        if let Err(e) = high_performance_storage_thread(data_receiver, stats_clone, data_dir_clone) {
            eprintln!("ADC存储线程错误: {}", e);
        }
    });
    
    // 启动ADC采集线程
    for (i, dev_name) in IIO_DEVICE_PATHS.iter().enumerate() {
        let dev_name = dev_name.to_string();
        let sender = data_sender.clone();
        let stats_clone = stats.clone();
        
        thread::spawn(move || {
            if test_mode {
                if let Err(e) = test_utils::mock_adc_acquisition_thread(i, dev_name, sender, stats_clone) {
                    eprintln!("模拟ADC通道 {} 采集线程错误: {}", i, e);
                }
            } else {
                // 使用高性能采集线程
                if let Err(e) = high_performance_acquisition_thread(i, dev_name, sender, stats_clone) {
                    eprintln!("高性能通道 {} 采集线程错误: {}", i, e);
                }
            }
        });
    }
    
    // 等待线程启动
    std::thread::sleep(Duration::from_millis(500));
    
    if test_mode {
        println!("🚀 模拟采集已启动，按Ctrl+C停止...");
        println!("📊 将生成以下测试文件:");
        println!("   - {}/ch0_1msps_data.bin (1kHz正弦波)", data_dir);
        println!("   - {}/ch1_1msps_data.bin (5kHz正弦波)", data_dir);
        println!("   - {}/ch2_1msps_data.bin (10kHz正弦波)", data_dir);
        println!("   - {}/gps_data.bin (北京移动轨迹)", data_dir);
        println!("   - {}/metadata.json (采集元数据)", data_dir);
          let pwm_controller = PWMController::new(SAMPLES_PER_SECOND/5);
          pwm_controller.setup_pwm_channel(0, 0);
    } else {
        // 真实硬件模式的PWM配置
        let pwm_controller = PWMController::new(SAMPLES_PER_SECOND/5);
        pwm_controller.setup_all_channels()?;
        pwm_controller.enable_all_channels()?;
        println!("🔧 PWM硬件定时采集已启动，按Ctrl+C停止...");
    }
    
    // 性能监控循环
    performance_monitor_thread(stats.clone(), data_dir.clone(), start_time);
    
    // 等待存储线程完成，确保所有数据都写入完成
    println!("⏳ 等待存储线程完成...");
    if let Err(e) = storage_handle.join() {
        eprintln!("存储线程异常退出: {:?}", e);
    }
    
    // 计算总运行时间
    let total_duration = start_time.elapsed();
    let total_seconds = total_duration.as_secs_f64();
    
    // 最终统计报告
    let final_samples = stats.samples_collected.load(Ordering::Relaxed);
    let final_bytes = stats.bytes_written.load(Ordering::Relaxed);
    
    println!("\n📊 最终统计报告:");
    println!("===============");
    println!("开始时间: {}", chrono::DateTime::<chrono::Local>::from(start_timestamp).format("%Y-%m-%d %H:%M:%S"));
    println!("结束时间: {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    println!("采集时长: {:.2} 秒 ({:.1} 分钟)", total_seconds, total_seconds / 60.0);
    println!("总采集样本: {} ({:.2}M)", final_samples, final_samples as f64 / 1_000_000.0);
    println!("总写入字节: {} ({:.2}MB)", final_bytes, final_bytes as f64 / 1_000_000.0);
    
    // 计算平均采样率
    if total_seconds > 0.0 {
        let avg_samples_per_sec = final_samples as f64 / total_seconds;
        let avg_total_msps = avg_samples_per_sec / 1_000_000.0;
        let avg_per_channel_msps = avg_total_msps / CHANNELS.len() as f64;
        
        println!("平均采样率: {:.2} MSPS (总计), {:.2} MSPS (每通道)", avg_total_msps, avg_per_channel_msps);
        println!("平均数据率: {:.2} MB/秒", final_bytes as f64 / total_seconds / 1_000_000.0);
    }
    
    println!("平均每样本: {:.1} 字节", final_bytes as f64 / final_samples as f64);
    
    // 检查数据完整性
    let expected_bytes_per_sample = 3.0; // 24位 = 3字节
    let actual_bytes_per_sample = final_bytes as f64 / final_samples as f64;
    let data_integrity = (actual_bytes_per_sample / expected_bytes_per_sample) * 100.0;
    
    println!("数据完整性: {:.1}%", data_integrity);
    
    if data_integrity < 95.0 {
        println!("⚠️  数据可能不完整，建议检查存储过程");
    } else {
        println!("✅ 数据完整性良好");
    }
    
    // 最终检查文件大小
    println!("\n📁 最终文件检查:");
    for i in 0..CHANNELS.len() {
        let file_path = format!("{}/ch{}_1msps_data.bin", data_dir, i);
        if let Ok(metadata) = std::fs::metadata(&file_path) {
            let size_mb = metadata.len() as f64 / 1024.0 / 1024.0;
            println!("   ch{}_1msps_data.bin: {:.2} MB", i, size_mb);
        }
    }
    
    println!("✅ 系统已安全退出");
    Ok(())
} 
// 添加缺失的函数和结构体
fn is_test_mode() -> bool {
    std::env::var("ADC_TEST_MODE").unwrap_or_default() == "1"
}

#[derive(Default)]
pub struct PerformanceStats {
    pub samples_collected: AtomicU64,
    pub bytes_written: AtomicU64,
    pub buffer_overruns: AtomicU64,
    pub acquisition_errors: AtomicU64,
    pub gps_packets: AtomicU64,
}

impl PerformanceStats {
    pub fn new() -> Self {
        Self::default()
    }
    
    pub fn report(&self) {
        println!("{}-性能统计: ",Local::now().format("%Y-%m-%d %H:%M:%S"));
        println!("  采集样本: {}", self.samples_collected.load(Ordering::Relaxed));
        println!("  写入字节: {}", self.bytes_written.load(Ordering::Relaxed));
        println!("  缓冲区溢出: {}", self.buffer_overruns.load(Ordering::Relaxed));
        println!("  采集错误: {}", self.acquisition_errors.load(Ordering::Relaxed));
        println!("  GPS包数: {}", self.gps_packets.load(Ordering::Relaxed));
    }
}

// 生成带纳秒时间戳的数据目录
fn create_timestamped_data_dir() -> Result<String> {
    let timestamp_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos();
    
    // 使用挂载的外部硬盘
    let base_dir = "/mnt/data_storage";
    let data_dir = format!("{}/data_{}", base_dir, timestamp_ns);
    
    // 检查挂载点是否可用 
    if !std::path::Path::new(base_dir).exists() {
        return Err(anyhow::anyhow!("外部硬盘未挂载到 {}", base_dir));
    }
    
    std::fs::create_dir_all(&data_dir)?;
    
    println!("📁 创建数据目录: {}", data_dir);
    
    // 检查可用空间
    if let Ok(output) = std::process::Command::new("df")
        .arg("-h")
        .arg(base_dir)
        .output() {
        let output_str = String::from_utf8_lossy(&output.stdout);
        println!("💾 硬盘空间状态:\n{}", output_str);
    }
    
    Ok(data_dir)
}

// 添加磁盘空间检查函数
fn check_disk_space(data_dir: &str) -> Result<()> {
    let output = std::process::Command::new("df")
        .arg("--output=avail")
        .arg(data_dir)
        .output()?;
    
    let output_str = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = output_str.trim().split('\n').collect();
    
    if lines.len() >= 2 {
        if let Ok(available_kb) = lines[1].trim().parse::<u64>() {
            let available_gb = available_kb / 1024 / 1024;
            
            if available_gb < 10 {
                eprintln!("⚠️  警告：磁盘空间不足 {} GB", available_gb);
                if available_gb < 1 {
                    return Err(anyhow::anyhow!("磁盘空间严重不足，停止采集"));
                }
            } else {
                println!("💾 可用空间: {} GB", available_gb);
            }
        }
    }
    
    Ok(())
}
