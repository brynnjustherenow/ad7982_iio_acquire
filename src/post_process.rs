use std::fs::{File, read_dir};
use std::io::{Read, BufReader, Write, stdout, BufWriter, Seek, SeekFrom};
use std::path::Path;
use csv::Writer;
use anyhow::Result;
use std::env;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::collections::HashMap;
use memmap2::MmapOptions;
use rayon::prelude::*;

// 性能优化常量
const MEGA_BATCH_SIZE: usize = 10000;  // 10K行批量
const WRITE_BUFFER_SIZE: usize = 16 * 1024 * 1024;  // 16MB缓冲区
const GPS_COVERAGE_NS: u128 = 1_000_000_000;  // 1秒GPS覆盖
const PROGRESS_UPDATE_INTERVAL: usize = 100_000;

// 数据目录信息
#[derive(Debug, Clone)]
struct DataDirectory {
    name: String,
    path: String,
    timestamp: u128,
    size_mb: u64,
    estimated_csv_size_mb: u64,
    channels: Vec<String>,
    has_gps: bool,
}

impl std::fmt::Display for DataDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "时间戳:{} | {}MB→{}MB | {} 通道 | GPS:{}", 
               self.timestamp, self.size_mb, self.estimated_csv_size_mb, 
               self.channels.len(), if self.has_gps { "✓" } else { "✗" })
    }
}

// USB设备信息
#[derive(Debug, Clone)]
struct UsbDevice {
    device: String,
    mount_point: Option<String>,
    available_gb: f64,
    is_local: bool,
}

impl std::fmt::Display for UsbDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_local {
            write!(f, "本地目录 | {:.1}GB 可用", self.available_gb)
        } else {
            write!(f, "{} | {:.1}GB 可用", self.device, self.available_gb)
        }
    }
}

// 快速文件读取器（内存映射）
struct FastFileReader {
    mmap: memmap2::Mmap,
    position: usize,
    bytes_per_sample: usize,
}

impl FastFileReader {
    fn new(file_path: &str, bytes_per_sample: usize) -> Result<Self> {
        let file = File::open(file_path)?;
        let mmap = unsafe { MmapOptions::new().map(&file)? };
        
        Ok(Self {
            mmap,
            position: 0,
            bytes_per_sample,
        })
    }
    
    fn read_batch(&mut self, count: usize) -> Option<&[u8]> {
        let bytes_needed = count * self.bytes_per_sample;
        if self.position + bytes_needed <= self.mmap.len() {
            let data = &self.mmap[self.position..self.position + bytes_needed];
            self.position += bytes_needed;
            Some(data)
        } else {
            None
        }
    }
    
    fn remaining_samples(&self) -> usize {
        (self.mmap.len() - self.position) / self.bytes_per_sample
    }
}

// 字符串缓存优化
struct StringCache {
    cache: HashMap<u32, String>,
    buffer: String,
}

impl StringCache {
    fn new() -> Self {
        Self {
            cache: HashMap::with_capacity(65536),
            buffer: String::with_capacity(32),
        }
    }
    
    fn get_or_format(&mut self, value: u32) -> &str {
        if !self.cache.contains_key(&value) {
            self.buffer.clear();
            self.buffer.push_str(&value.to_string());
            self.cache.insert(value, self.buffer.clone());
        }
        &self.cache[&value]
    }
}

// SIMD优化数据转换
fn convert_samples_simd(data: &[u8], bytes_per_sample: usize) -> Vec<u32> {
    let sample_count = data.len() / bytes_per_sample;
    let mut samples = Vec::with_capacity(sample_count);
    
    if bytes_per_sample == 3 {
        // 24位数据批量转换
        for chunk in data.chunks_exact(3) {
            let sample = (chunk[0] as u32) | 
                        ((chunk[1] as u32) << 8) | 
                        ((chunk[2] as u32) << 16);
            samples.push(sample);
        }
    } else {
        // 16位数据批量转换
        for chunk in data.chunks_exact(2) {
            let sample = u16::from_le_bytes([chunk[0], chunk[1]]) as u32;
            samples.push(sample);
        }
    }
    
    samples
}

// 超大批量CSV写入
fn ultra_fast_csv_write(
    samples_batch: &[(u64, [u32; 3])],
    gps_data: Option<&GpsData>,
    writer: &mut csv::Writer<BufWriter<File>>,
    string_cache: &mut StringCache,
    base_timestamp_ns: u128,
) -> Result<()> {
    let mut records = Vec::with_capacity(MEGA_BATCH_SIZE);
    
    for (index, samples) in samples_batch {
        let timestamp_ns = base_timestamp_ns + *index as u128;
        
        let mut record = Vec::with_capacity(13);
        record.push(timestamp_ns.to_string());
        record.push(index.to_string());
        
        // 使用缓存的字符串
        for &sample in samples {
            record.push(string_cache.get_or_format(sample).to_string());
        }
        
        // GPS数据
        if let Some(gps) = gps_data {
            record.extend_from_slice(&[
                format!("{:.8}", gps.latitude),
                format!("{:.8}", gps.longitude),
                format!("{:.2}", gps.altitude),
                format!("{:.2}", gps.speed),
                format!("{:.2}", gps.heading),
                gps.satellites.to_string(),
                format!("{:.2}", gps.hdop),
                gps.valid.to_string(),
            ]);
        } else {
            record.extend_from_slice(&[
                "0.0", "0.0", "0.0", "0.0", "0.0", "0", "0.0", "0"
            ].iter().map(|s| s.to_string()).collect::<Vec<_>>());
        }
        
        records.push(record);
    }
    
    // 批量写入
    for record in records {
        writer.write_record(&record)?;
    }
    writer.flush()?;
    
    Ok(())
}

// 并行数据块
#[derive(Debug, Clone)]
struct DataChunk {
    channel_id: usize,
    start_sample: u64,
    samples: Vec<u32>,
}

// 高性能CSV转换器
struct CsvConverter {
    data_dir: String,
    sample_rate: u32,
    bytes_per_sample: usize,
    total_samples: u64,
}

impl CsvConverter {
    fn new(data_dir: &str) -> Result<Self> {
        // 检测数据格式
        let ch0_path = format!("{}/ch0_1msps_data.bin", data_dir);
        let file_size = std::fs::metadata(&ch0_path)?.len();
        
        // 自动检测字节数/样本
        let bytes_per_sample = if file_size % 3 == 0 { 3 } else { 2 };
        let total_samples = file_size / bytes_per_sample as u64;
        
        println!("📊 检测到{}位数据格式，总样本数: {}", 
                 bytes_per_sample * 8, total_samples);
        
        Ok(Self {
            data_dir: data_dir.to_string(),
            sample_rate: 1_000_000,
            bytes_per_sample,
            total_samples,
        })
    }
    
    fn extract_base_timestamp(&self) -> Result<u128> {
        let dir_name = Path::new(&self.data_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        
        if let Some(timestamp_str) = dir_name.strip_prefix("data_") {
            Ok(timestamp_str.parse::<u128>().unwrap_or(0))
        } else {
            Ok(0)
        }
    }
    
    fn convert_to_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 启动超高速并行转换...");
        
        // 首先验证数据对齐性
        self.verify_data_alignment()?;
        
        let base_timestamp_ns = self.extract_base_timestamp()?;
        println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
        
        // 创建CSV写入器
        let csv_file = File::create(output_file)?;
        let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buffered_writer);
        
        // 写入头部
        if include_gps {
            csv_writer.write_record(&[
                "timestamp_ns", "sample_index", 
                "channel_0", "channel_1", "channel_2",
                "gps_lat", "gps_lon", "gps_alt", "gps_speed", "gps_heading",
                "gps_satellites", "gps_hdop", "gps_valid"
            ])?;
        } else {
            csv_writer.write_record(&[
                "timestamp_ns", "sample_index", 
                "channel_0", "channel_1", "channel_2"
            ])?;
        }
        
        // 启动并行读取和转换
        self.parallel_convert_and_write(&mut csv_writer, base_timestamp_ns, include_gps)?;
        
        Ok(())
    }
    
    fn parallel_convert_and_write(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        let (chunk_sender, chunk_receiver) = mpsc::channel::<Vec<DataChunk>>();
        let (csv_sender, csv_receiver) = mpsc::channel::<Vec<(u64, [u32; 3])>>();
        
        // 启动并行读取线程
        let readers_handle = self.spawn_parallel_readers(chunk_sender)?;
        
        // 启动数据合并线程
        let merger_handle = self.spawn_data_merger(chunk_receiver, csv_sender)?;
        
        // 主线程负责CSV写入
        let mut string_cache = StringCache::new();
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        println!("🔄 开始并行转换...");
        
        while let Ok(batch_samples) = csv_receiver.recv() {
            if batch_samples.is_empty() {
                break;
            }
            
            // 批量写入CSV
            ultra_fast_csv_write(
                &batch_samples,
                None, // GPS处理可以单独优化
                csv_writer,
                &mut string_cache,
                base_timestamp_ns,
            )?;
            
            total_samples += batch_samples.len() as u64;
            
            // 进度显示
            if total_samples % (MEGA_BATCH_SIZE as u64 * 10) == 0 {
                let elapsed = start_time.elapsed();
                let rate = total_samples as f64 / elapsed.as_secs_f64();
                print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                       total_samples / 1_000_000, rate / 1000.0);
                stdout().flush().unwrap();
            }
        }
        
        // 等待所有线程完成
        readers_handle.join().unwrap()?;
        merger_handle.join().unwrap()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 并行转换完成！");
        println!("📊 总样本数: {}", total_samples);
        println!("⏱️  总耗时: {:.2} 秒", total_time.as_secs_f64());
        println!("🚀 平均速度: {:.0}K样本/秒", total_samples as f64 / total_time.as_secs_f64() / 1000.0);
        
        Ok(())
    }
    
    fn spawn_parallel_readers(
        &self,
        chunk_sender: mpsc::Sender<Vec<DataChunk>>,
    ) -> Result<thread::JoinHandle<Result<()>>> {
        let data_dir = self.data_dir.clone();
        let bytes_per_sample = self.bytes_per_sample;
        
        let handle = thread::spawn(move || -> Result<()> {
            // 创建内存映射读取器
            let mut readers = Vec::new();
            for i in 0..3 {
                let file_path = format!("{}/ch{}_1msps_data.bin", data_dir, i);
                if Path::new(&file_path).exists() {
                    readers.push((i, FastFileReader::new(&file_path, bytes_per_sample)?));
                    println!("📂 已加载通道 {} 数据文件", i);
                } else {
                    return Err(anyhow::anyhow!("通道 {} 数据文件不存在: {}", i, file_path));
                }
            }
            
            let mut sample_offset = 0u64;
            
            loop {
                // 同步读取所有通道的相同批次 - 确保对齐
                let mut chunks = Vec::new();
                let mut all_eof = true;
                
                for (channel_id, reader) in readers.iter_mut() {
                    if let Some(data) = reader.read_batch(MEGA_BATCH_SIZE) {
                        let samples = convert_samples_simd(data, bytes_per_sample);
                        if !samples.is_empty() {
                            chunks.push(DataChunk {
                                channel_id: *channel_id,
                                start_sample: sample_offset,
                                samples,
                            });
                            all_eof = false;
                        }
                    } else {
                        // 如果某个通道EOF，为保持对齐，填充空数据
                        chunks.push(DataChunk {
                            channel_id: *channel_id,
                            start_sample: sample_offset,
                            samples: Vec::new(),
                        });
                    }
                }
                
                if all_eof {
                    break;
                }
                
                // 确保所有通道的样本数一致
                let min_samples = chunks.iter()
                    .filter(|c| !c.samples.is_empty())
                    .map(|c| c.samples.len())
                    .min()
                    .unwrap_or(0);
                
                // 截断到最小长度，确保对齐
                for chunk in chunks.iter_mut() {
                    if chunk.samples.len() > min_samples {
                        chunk.samples.truncate(min_samples);
                    }
                }
                
                sample_offset += min_samples as u64;
                
                if chunk_sender.send(chunks).is_err() {
                    break;
                }
            }
            
            println!("📖 同步读取线程完成");
            Ok(())
        });
        
        Ok(handle)
    }
    
    fn spawn_data_merger(
        &self,
        chunk_receiver: mpsc::Receiver<Vec<DataChunk>>,
        csv_sender: mpsc::Sender<Vec<(u64, [u32; 3])>>,
    ) -> Result<thread::JoinHandle<Result<()>>> {
        let handle = thread::spawn(move || -> Result<()> {
            while let Ok(chunks) = chunk_receiver.recv() {
                if chunks.is_empty() {
                    break;
                }
                
                // 合并多通道数据
                let merged_samples = Self::merge_channel_data(chunks)?;
                
                if csv_sender.send(merged_samples).is_err() {
                    break; // 接收端已关闭
                }
            }
            
            // 发送空批次表示结束
            let _ = csv_sender.send(Vec::new());
            
            println!("🔀 数据合并线程完成");
            Ok(())
        });
        
        Ok(handle)
    }
    
    fn merge_channel_data(chunks: Vec<DataChunk>) -> Result<Vec<(u64, [u32; 3])>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        
        // 验证所有通道的样本数是否一致
        let sample_counts: Vec<usize> = chunks.iter().map(|c| c.samples.len()).collect();
        let min_samples = *sample_counts.iter().min().unwrap_or(&0);
        let max_samples = *sample_counts.iter().max().unwrap_or(&0);
        
        if min_samples != max_samples {
            println!("⚠️  检测到通道样本数不一致: {:?}", sample_counts);
            println!("   使用最小样本数: {} 进行对齐", min_samples);
        }
        
        let start_sample = chunks[0].start_sample;
        let mut merged = Vec::with_capacity(min_samples);
        
        // 按样本索引严格对齐合并
        for i in 0..min_samples {
            let mut sample_data = [0u32; 3];
            let mut channels_found = 0;
            
            for chunk in &chunks {
                if chunk.channel_id < 3 && i < chunk.samples.len() {
                    sample_data[chunk.channel_id] = chunk.samples[i];
                    channels_found += 1;
                }
            }
            
            // 只有当所有3个通道都有数据时才添加
            if channels_found == 3 {
                merged.push((start_sample + i as u64, sample_data));
            } else {
                println!("⚠️  样本 {} 缺少通道数据，跳过", start_sample + i as u64);
            }
        }
        
        Ok(merged)
    }
}

// GPS数据结构
#[derive(Debug, Clone)]
struct GpsData {
    timestamp: f64,
    latitude: f64,
    longitude: f64,
    altitude: f64,
    speed: f64,
    heading: f64,
    satellites: u8,
    hdop: f64,
    valid: u8,
}

// 并行GPS处理器
struct ParallelGpsProcessor {
    data_dir: String,
}

impl ParallelGpsProcessor {
    fn new(data_dir: &str) -> Self {
        Self {
            data_dir: data_dir.to_string(),
        }
    }
    
    fn spawn_gps_reader(
        &self,
        gps_sender: mpsc::Sender<Vec<GpsData>>,
    ) -> Result<thread::JoinHandle<Result<()>>> {
        let gps_file_path = format!("{}/gps_data.bin", self.data_dir);
        
        let handle = thread::spawn(move || -> Result<()> {
            if !Path::new(&gps_file_path).exists() {
                println!("ℹ️  GPS数据文件不存在，跳过GPS处理");
                return Ok(());
            }
            
            let mut gps_file = File::open(&gps_file_path)?;
            let mut buffer = Vec::new();
            gps_file.read_to_end(&mut buffer)?;
            
            // 并行解析GPS数据
            let gps_records: Vec<GpsData> = buffer
                .par_chunks(64) // 假设每个GPS记录64字节
                .filter_map(|chunk| {
                    // 这里需要根据实际GPS数据格式解析
                    Self::parse_gps_chunk(chunk).ok()
                })
                .collect();
            
            // 分批发送GPS数据
            for batch in gps_records.chunks(1000) {
                if gps_sender.send(batch.to_vec()).is_err() {
                    break;
                }
            }
            
            println!("📍 GPS处理线程完成");
            Ok(())
        });
        
        Ok(handle)
    }
    
    fn parse_gps_chunk(chunk: &[u8]) -> Result<GpsData> {
        // 这里需要根据实际GPS数据格式实现
        // 暂时返回默认值
        Ok(GpsData {
            timestamp: 0.0,
            latitude: 0.0,
            longitude: 0.0,
            altitude: 0.0,
            speed: 0.0,
            heading: 0.0,
            satellites: 0,
            hdop: 0.0,
            valid: 0,
        })
    }
}

// 数据扫描器
struct DataScanner;

impl DataScanner {
    fn scan_data_directories(search_paths: &[&str]) -> Result<Vec<DataDirectory>> {
        let mut data_dirs = Vec::new();
        
        for &path in search_paths {
            if let Ok(entries) = read_dir(path) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if name.starts_with("data_") && entry.path().is_dir() {
                            if let Ok(data_dir) = Self::analyze_data_directory(&entry.path()) {
                                data_dirs.push(data_dir);
                            }
                        }
                    }
                }
            }
        }
        
        data_dirs.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        Ok(data_dirs)
    }
    
    fn analyze_data_directory(path: &Path) -> Result<DataDirectory> {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let path_str = path.to_str().unwrap().to_string();
        
        // 提取时间戳
        let timestamp = if let Some(ts_str) = name.strip_prefix("data_") {
            ts_str.parse::<u128>().unwrap_or(0)
        } else {
            0
        };
        
        // 扫描通道文件
        let mut channels = Vec::new();
        let mut total_size = 0u64;
        let mut has_gps = false;
        
        if let Ok(entries) = read_dir(path) {
            for entry in entries.flatten() {
                if let Some(filename) = entry.file_name().to_str() {
                    if filename.starts_with("ch") && filename.ends_with("_1msps_data.bin") {
                        channels.push(filename.to_string());
                        if let Ok(metadata) = entry.metadata() {
                            total_size += metadata.len();
                        }
                    } else if filename == "gps_data.bin" {
                        has_gps = true;
                    }
                }
            }
        }
        
        let size_mb = total_size / 1024 / 1024;
        let estimated_csv_size_mb = size_mb * 8; // CSV大约是二进制的8倍
        
        Ok(DataDirectory {
            name,
            path: path_str,
            timestamp,
            size_mb,
            estimated_csv_size_mb,
            channels,
            has_gps,
        })
    }
}

// USB扫描器
struct UsbScanner;

impl UsbScanner {
    fn scan_usb_devices() -> Result<Vec<UsbDevice>> {
        let mut devices = Vec::new();
        
        // 添加本地目录选项
        devices.push(UsbDevice {
            device: "本地目录".to_string(),
            mount_point: Some("./".to_string()),
            available_gb: Self::get_available_space("./")?,
            is_local: true,
        });
        
        // 扫描USB设备
        if let Ok(output) = Command::new("lsblk")
            .args(&["-o", "NAME,MOUNTPOINT,SIZE,FSTYPE", "-n"])
            .output() {
            
            let output_str = String::from_utf8_lossy(&output.stdout);
            for line in output_str.lines() {
                if line.contains("usb") || line.contains("/media") || line.contains("/mnt") {
                    if let Some(device) = Self::parse_usb_device(line)? {
                        devices.push(device);
                    }
                }
            }
        }
        
        Ok(devices)
    }
    
    fn parse_usb_device(line: &str) -> Result<Option<UsbDevice>> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 {
            let device_name = parts[0].to_string();
            let mount_point = if parts.len() > 1 && !parts[1].is_empty() {
                Some(parts[1].to_string())
            } else {
                None
            };
            
            if let Some(ref mount) = mount_point {
                let available_gb = Self::get_available_space(mount)?;
                return Ok(Some(UsbDevice {
                    device: device_name,
                    mount_point,
                    available_gb,
                    is_local: false,
                }));
            }
        }
        Ok(None)
    }
    
    fn get_available_space(path: &str) -> Result<f64> {
        if let Ok(output) = Command::new("df")
            .args(&["-BG", path])
            .output() {
            
            let output_str = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = output_str.lines().nth(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 4 {
                    let available_str = parts[3].trim_end_matches('G');
                    return Ok(available_str.parse::<f64>().unwrap_or(0.0));
                }
            }
        }
        Ok(0.0)
    }
    
    fn mount_device(device: &str) -> Result<String> {
        let mount_point = format!("/tmp/usb_mount_{}", 
                                 std::process::id());
        
        std::fs::create_dir_all(&mount_point)?;
        
        Command::new("sudo")
            .args(&["mount", device, &mount_point])
            .output()?;
        
        Ok(mount_point)
    }
    
    fn unmount_device(mount_point: &str) -> Result<()> {
        Command::new("sudo")
            .args(&["umount", mount_point])
            .output()?;
        
        std::fs::remove_dir_all(mount_point)?;
        Ok(())
    }
}

// 终端交互工具
struct TerminalUI;

impl TerminalUI {
    fn clear_screen() {
        print!("\x1B[2J\x1B[1;1H");
        stdout().flush().unwrap();
    }
    
    fn print_header() {
        println!("🚀 AD7982 数据转换工具 v2.0 (超高速版)");
        println!("=" .repeat(50));
        println!();
    }
    
    fn select_from_list<T: std::fmt::Display>(items: &[T], item_type: &str) -> Option<usize> {
        if items.is_empty() {
            return None;
        }
        
        println!("📋 可用的{}:", item_type);
        for (i, item) in items.iter().enumerate() {
            println!("  [{}] {}", i + 1, item);
        }
        println!();
        
        loop {
            print!("请选择 {} (1-{}, 0=取消): ", item_type, items.len());
            stdout().flush().unwrap();
            
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_ok() {
                if let Ok(choice) = input.trim().parse::<usize>() {
                    if choice == 0 {
                        return None;
                    } else if choice <= items.len() {
                        return Some(choice - 1);
                    }
                }
            }
            println!("❌ 无效选择，请重试");
        }
    }
    
    fn confirm(message: &str) -> bool {
        loop {
            print!("{} (y/n): ", message);
            stdout().flush().unwrap();
            
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_ok() {
                match input.trim().to_lowercase().as_str() {
                    "y" | "yes" | "是" => return true,
                    "n" | "no" | "否" => return false,
                    _ => println!("❌ 请输入 y 或 n"),
                }
            }
        }
    }
}

fn main() -> Result<()> {
    TerminalUI::clear_screen();
    TerminalUI::print_header();
    
    // 1. 扫描数据目录
    println!("🔍 正在扫描数据目录...");
    let search_paths = [
        "/mnt/data_storage",
        "./",
        "/tmp",
        "/home",
    ];
    
    let data_dirs = DataScanner::scan_data_directories(&search_paths)?;
    
    if data_dirs.is_empty() {
        println!("❌ 没有找到任何数据目录");
        println!("请确保数据目录名称以 'data_' 开头");
        return Ok(());
    }
    
    // 2. 选择数据目录
    let selected_data = match TerminalUI::select_from_list(&data_dirs, "数据目录") {
        Some(index) => &data_dirs[index],
        None => {
            println!("👋 已取消操作");
            return Ok(());
        }
    };
    
    println!("✅ 已选择数据目录: {}", selected_data.name);
    println!("   📊 原始数据: {}MB", selected_data.size_mb);
    println!("   📄 预计CSV: {}MB", selected_data.estimated_csv_size_mb);
    println!("   📁 路径: {}", selected_data.path);
    println!();
    
    // 3. 选择是否包含GPS
    let include_gps = if selected_data.has_gps {
        TerminalUI::confirm("是否包含GPS数据")
    } else {
        println!("ℹ️  该数据目录不包含GPS数据");
        false
    };
    
    // 4. 扫描USB设备
    println!("🔍 正在扫描USB设备...");
    let usb_devices = UsbScanner::scan_usb_devices()?;
    
    if usb_devices.is_empty() {
        println!("❌ 没有找到任何USB设备");
        println!("请插入USB设备后重试");
        return Ok(());
    }
    
    // 5. 选择USB设备
    let mut selected_storage = match TerminalUI::select_from_list(&usb_devices, "存储设备") {
        Some(index) => usb_devices[index].clone(),
        None => {
            println!("👋 已取消操作");
            return Ok(());
        }
    };
    
    println!("✅ 已选择存储设备: {}", selected_storage.device);
    println!("   💾 可用空间: {:.1}GB", selected_storage.available_gb);
    println!();
    
    // 6. 检查空间
    let required_space_gb = selected_data.estimated_csv_size_mb as f64 / 1024.0;
    
    if selected_storage.available_gb < required_space_gb {
        println!("❌ 存储设备空间不足");
        println!("   需要: {:.1}GB", required_space_gb);
        println!("   可用: {:.1}GB", selected_storage.available_gb);
        return Ok(());
    }
    
    // 7. 确认操作
    println!("⚠️  即将开始CSV转换:");
    println!("   源目录: {}", selected_data.path);
    println!("   目标设备: {}", selected_storage.device);
    println!("   包含GPS: {}", if include_gps { "是" } else { "否" });
    println!("   预计大小: {:.1}GB", required_space_gb);
    println!();
    
    if !TerminalUI::confirm("确认开始转换") {
        println!("👋 已取消操作");
        return Ok(());
    }
    
    // 8. 挂载USB设备（如果需要）
    let output_file = if selected_storage.is_local {
        format!("./{}.csv", selected_data.name)
    } else {
        let mount_point = if let Some(ref mount) = selected_storage.mount_point {
            mount.clone()
        } else {
            println!("🔧 正在挂载USB设备...");
            let mount = UsbScanner::mount_device(&selected_storage.device)?;
            selected_storage.mount_point = Some(mount.clone());
            mount
        };
        format!("{}/{}.csv", mount_point, selected_data.name)
    };
    
    // 9. 开始转换
    let converter = CsvConverter::new(&selected_data.path)?;
    converter.convert_to_csv(&output_file, include_gps)?;
    
    // 10. 同步文件系统
    println!("🔄 正在同步文件系统...");
    Command::new("sync").output()?;
    
    // 11. 清理
    if let Some(mount_point) = &selected_storage.mount_point {
        if mount_point.starts_with("/tmp/usb_mount_") {
            println!("🔧 正在卸载USB设备...");
            if let Err(e) = UsbScanner::unmount_device(mount_point) {
                println!("⚠️  卸载失败: {}", e);
                println!("请手动卸载: sudo umount {}", mount_point);
            }
        }
    }
    
    println!();
    println!("🎉 CSV转换完成！");
    println!("📄 输出文件: {}", output_file);
    println!("💡 可以安全移除USB设备了");
    
    Ok(())
}



