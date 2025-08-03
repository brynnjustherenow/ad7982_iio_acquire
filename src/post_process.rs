use std::fs::{File, read_dir};
use std::io::{Read, Write, stdout, BufWriter};
use std::path::Path;
use csv;
use anyhow::Result;
use std::env;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::collections::HashMap;
use memmap2::MmapOptions;
use rayon::prelude::*;

// 常量定义
const MEGA_BATCH_SIZE: usize = 100_000;
const WRITE_BUFFER_SIZE: usize = 8 * 1024 * 1024; // 8MB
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

// 字符串缓存
struct StringCache {
    cache: HashMap<u32, String>,
}

impl StringCache {
    fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }
    
    fn get_or_format(&mut self, value: u32) -> &str {
        self.cache.entry(value).or_insert_with(|| value.to_string())
    }
}

// SIMD优化数据转换
fn convert_samples_simd(data: &[u8], bytes_per_sample: usize) -> Vec<u32> {
    let mut samples = Vec::new();
    
    if bytes_per_sample == 3 {
        // 24位数据转换
        for chunk in data.chunks_exact(3) {
            let sample = ((chunk[2] as u32) << 16) | 
                        ((chunk[1] as u32) << 8) | 
                        (chunk[0] as u32);
            samples.push(sample);
        }
    } else if bytes_per_sample == 2 {
        // 16位数据转换
        for chunk in data.chunks_exact(2) {
            let sample = ((chunk[1] as u32) << 8) | (chunk[0] as u32);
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
    include_gps: bool,  // 添加这个参数
) -> Result<()> {
    let mut records = Vec::with_capacity(MEGA_BATCH_SIZE);
    
    for (index, samples) in samples_batch {
        let timestamp_ns = base_timestamp_ns + *index as u128;
        
        let mut record = Vec::new();
        record.push(timestamp_ns.to_string());
        record.push(index.to_string());
        
        // 使用缓存的字符串
        for &sample in samples {
            record.push(string_cache.get_or_format(sample).to_string());
        }
        
        // GPS数据 - 只有在include_gps为true时才添加
        if include_gps {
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
                    "0.0".to_string(), "0.0".to_string(), "0.0".to_string(), 
                    "0.0".to_string(), "0.0".to_string(), "0".to_string(), 
                    "0.0".to_string(), "0".to_string()
                ]);
            }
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

// 数据块结构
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
        println!("🚀 启动高速流式转换...");
        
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
        
        // 使用优化的流式转换
        self.optimized_stream_convert(&mut csv_writer, base_timestamp_ns, include_gps)?;
        
        Ok(())
    }
    
    fn optimized_stream_convert(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        println!("🔄 开始优化流式转换...");
        
        // 初始化GPS缓存（如果需要）
        let mut gps_cache = if include_gps {
            let gps_file_path = format!("{}/gps_data.bin", self.data_dir);
            if Path::new(&gps_file_path).exists() {
                let mut cache = GpsCache::new(&gps_file_path, 10000)?; // 缓存10K条GPS记录
                cache.load_next_batch()?;
                Some(cache)
            } else {
                println!("ℹ️  GPS数据文件不存在: {}", gps_file_path);
                None
            }
        } else {
            None
        };
        
        // 使用内存映射打开所有通道文件
        let mut mmaps = Vec::new();
        for channel_id in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, channel_id);
            let file = File::open(&file_path)?;
            let mmap = unsafe { MmapOptions::new().map(&file)? };
            mmaps.push(mmap);
        }
        
        let mut string_cache = StringCache::new();
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        // 计算最小文件大小
        let min_file_size = mmaps.iter()
            .map(|mmap| mmap.len())
            .min()
            .unwrap_or(0);
        
        let samples_per_file = min_file_size / self.bytes_per_sample;
        println!("📊 每个文件样本数: {}", samples_per_file);
        
        // 批量处理
        let batch_size = 50_000;
        let mut batch_records = Vec::with_capacity(batch_size);
        
        for sample_index in 0..samples_per_file {
            let timestamp_ns = base_timestamp_ns + sample_index as u128;
            
            // 直接从内存映射读取所有通道数据
            let mut samples = [0u32; 3];
            for (channel_id, mmap) in mmaps.iter().enumerate() {
                let offset = sample_index * self.bytes_per_sample;
                if offset + self.bytes_per_sample <= mmap.len() {
                    let sample_bytes = &mmap[offset..offset + self.bytes_per_sample];
                    samples[channel_id] = match self.bytes_per_sample {
                        2 => u16::from_le_bytes([sample_bytes[0], sample_bytes[1]]) as u32,
                        3 => {
                            (sample_bytes[0] as u32) |
                            ((sample_bytes[1] as u32) << 8) |
                            ((sample_bytes[2] as u32) << 16)
                        }
                        _ => 0,
                    };
                }
            }
            
            // 构建记录
            let mut record = Vec::with_capacity(if include_gps { 13 } else { 5 });
            record.push(timestamp_ns.to_string());
            record.push(sample_index.to_string());
            
            // 添加通道数据
            for &sample in &samples {
                record.push(string_cache.get_or_format(sample).to_string());
            }
            
            // GPS数据 - 使用缓存
            if include_gps {
                if let Some(ref mut cache) = gps_cache {
                    if let Ok(Some(gps)) = cache.get_gps_for_timestamp(timestamp_ns) {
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
                        // 没有GPS数据时填充空值
                        record.extend_from_slice(&[
                            "".to_string(), "".to_string(), "".to_string(),
                            "".to_string(), "".to_string(), "".to_string(),
                            "".to_string(), "".to_string()
                        ]);
                    }
                } else {
                    // GPS缓存未初始化，填充空值
                    record.extend_from_slice(&[
                        "".to_string(), "".to_string(), "".to_string(),
                        "".to_string(), "".to_string(), "".to_string(),
                        "".to_string(), "".to_string()
                    ]);
                }
            }
            
            batch_records.push(record);
            
            // 批量写入
            if batch_records.len() >= batch_size {
                for record in &batch_records {
                    csv_writer.write_record(record)?;
                }
                batch_records.clear();
                csv_writer.flush()?;
                
                total_samples += batch_size as u64;
                
                // 进度显示
                if total_samples % 500_000 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
        }
        
        // 写入剩余记录
        if !batch_records.is_empty() {
            for record in &batch_records {
                csv_writer.write_record(record)?;
            }
            total_samples += batch_records.len() as u64;
        }
        
        csv_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 流式转换完成！");
        println!("📊 总样本数: {}", total_samples);
        println!("⏱️  总耗时: {:.2} 秒", total_time.as_secs_f64());
        println!("🚀 平均速度: {:.0}K样本/秒", total_samples as f64 / total_time.as_secs_f64() / 1000.0);
        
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
            
            // 批量写入CSV - 传递include_gps参数
            ultra_fast_csv_write(
                &batch_samples,
                None, // GPS处理可以单独优化
                csv_writer,
                &mut string_cache,
                base_timestamp_ns,
                include_gps,  // 添加这个参数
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
        
        // 找到最小样本数以保持对齐
        let min_samples = chunks.iter()
            .filter(|c| !c.samples.is_empty())
            .map(|c| c.samples.len())
            .min()
            .unwrap_or(0);
        
        let mut merged = Vec::new();
        
        for i in 0..min_samples {
            let mut sample_set = [0u32; 3]; // 固定大小数组
            
            for chunk in &chunks {
                if i < chunk.samples.len() && chunk.channel_id < 3 {
                    sample_set[chunk.channel_id] = chunk.samples[i];
                }
            }
            
            merged.push((i as u64, sample_set));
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
        println!("{}", "=".repeat(50));
        println!("🚀 AD7982 数据后处理工具 v{}", env!("CARGO_PKG_VERSION"));
        println!("{}", "=".repeat(50));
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

// 输出格式选项
#[derive(Debug, Clone)]
enum OutputFormat {
    FullCsv,        // 完整CSV格式
    CompactCsv,     // 紧凑CSV格式
    MatlabBinary,   // MATLAB兼容二进制
    Mat73,          // MATLAB v7.3格式
}

impl CsvConverter {
    fn convert_with_user_choice(&self, base_output_name: &str, include_gps: bool) -> Result<()> {
        let format = self.select_output_format();
        let estimated_size = self.estimate_output_size(&format, include_gps)?;
        
        println!("\n🚀 开始转换 (预计大小: {:.2}GB)...", estimated_size);
        
        match format {
            OutputFormat::FullCsv => {
                let output_file = format!("{}_full.csv", base_output_name);
                self.convert_to_csv(&output_file, include_gps)?;
            },
            OutputFormat::CompactCsv => {
                let output_file = format!("{}_compact.csv", base_output_name);
                self.convert_compact_csv(&output_file, include_gps)?;
            },
            OutputFormat::MatlabBinary => {
                self.convert_matlab_binary(base_output_name, include_gps)?;
            },
            OutputFormat::Mat73 => {
                let output_file = format!("{}.mat", base_output_name);
                self.convert_mat73(&output_file, include_gps)?;
            },
        }
        
        Ok(())
    }
    
    fn select_output_format(&self) -> OutputFormat {
        println!("\n📋 请选择输出格式:");
        println!("   1. 完整CSV格式 (最大兼容性)");
        println!("   2. 紧凑CSV格式 (减少约50%体积)");
        println!("   3. MATLAB二进制格式 (减少约90%体积, 含脚本)");
        println!("   4. MAT v7.3格式 (MATLAB原生, 压缩)");
        print!("请输入选择 (1-4): ");
        
        use std::io::{self, Write};
        io::stdout().flush().unwrap();
        
        let mut input = String::new();
        io::stdin().read_line(&mut input).unwrap();
        
        match input.trim() {
            "1" => OutputFormat::FullCsv,
            "2" => OutputFormat::CompactCsv,
            "3" => OutputFormat::MatlabBinary,
            "4" => OutputFormat::Mat73,
            _ => {
                println!("无效选择，使用默认格式: 紧凑CSV");
                OutputFormat::CompactCsv
            }
        }
    }
}

fn main() -> Result<()> {
    TerminalUI::clear_screen();
    TerminalUI::print_header();
    
    // 1-2. 扫描和选择数据目录 (保持不变)
    println!("🔍 正在扫描数据目录...");
    let search_paths = ["/mnt/data_storage", "./", "/tmp", "/home"];
    let data_dirs = DataScanner::scan_data_directories(&search_paths)?;
    
    if data_dirs.is_empty() {
        println!("❌ 没有找到任何数据目录");
        return Ok(());
    }
    
    let selected_data = match TerminalUI::select_from_list(&data_dirs, "数据目录") {
        Some(index) => &data_dirs[index],
        None => {
            println!("👋 已取消操作");
            return Ok(());
        }
    };
    
    println!("✅ 已选择数据目录: {}", selected_data.name);
    println!("   📊 原始数据: {}MB", selected_data.size_mb);
    println!("    路径: {}", selected_data.path);
    println!();
    
    // 3. 选择GPS选项
    let include_gps = if selected_data.has_gps {
        TerminalUI::confirm("是否包含GPS数据")
    } else {
        println!("ℹ️  该数据目录不包含GPS数据");
        false
    };
    
    // 4. 创建转换器并选择输出格式
    let converter = CsvConverter::new(&selected_data.path)?;
    let output_format = converter.select_output_format();
    
    // 5. 计算实际预计大小
    let required_space_gb = converter.estimate_output_size(&output_format, include_gps)?;
    
    println!("\n📊 预计输出大小: {:.2}GB", required_space_gb);
    
    // 6-7. 扫描USB设备和选择
    println!("🔍 正在扫描USB设备...");
    let usb_devices = UsbScanner::scan_usb_devices()?;
    
    if usb_devices.is_empty() {
        println!("❌ 没有找到任何USB设备");
        return Ok(());
    }
    
    let mut selected_storage = match TerminalUI::select_from_list(&usb_devices, "存储设备") {
        Some(index) => usb_devices[index].clone(),
        None => {
            println!("👋 已取消操作");
            return Ok(());
        }
    };
    
    println!("✅ 已选择存储设备: {}", selected_storage.device);
    println!("   💾 可用空间: {:.1}GB", selected_storage.available_gb);
    
    // 8. 检查空间（使用计算得出的大小）
    if selected_storage.available_gb < required_space_gb {
        println!("❌ 存储设备空间不足");
        println!("   需要: {:.2}GB", required_space_gb);
        println!("   可用: {:.1}GB", selected_storage.available_gb);
        return Ok(());
    }
    
    // 9. 确认操作（显示实际预计大小）
    println!("\n⚠️  即将开始数据转换:");
    println!("   源目录: {}", selected_data.path);
    println!("   目标设备: {}", selected_storage.device);
    println!("   输出格式: {:?}", output_format);
    println!("   包含GPS: {}", if include_gps { "是" } else { "否" });
    println!("   预计大小: {:.2}GB", required_space_gb);
    println!();
    
    if !TerminalUI::confirm("确认开始转换") {
        println!("👋 已取消操作");
        return Ok(());
    }
    
    // 10. 挂载USB设备（如果需要）
    let output_base = if selected_storage.is_local {
        format!("./{}", selected_data.name)
    } else {
        let mount_point = if let Some(ref mount) = selected_storage.mount_point {
            mount.clone()
        } else {
            println!("🔧 正在挂载USB设备...");
            let mount = UsbScanner::mount_device(&selected_storage.device)?;
            selected_storage.mount_point = Some(mount.clone());
            mount
        };
        format!("{}/{}", mount_point, selected_data.name)
    };
    
    // 11. 开始转换 - 让用户选择格式
    converter.convert_with_user_choice(&output_base, include_gps)?;
    
    // 12. 同步文件系统
    println!("🔄 正在同步文件系统...");
    Command::new("sync").output()?;
    
    // 13. 清理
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
    println!("🎉 数据转换完成！");
    println!("📄 输出文件已保存到: {}", output_base);
    println!("💡 可以安全移除USB设备了");
    
    Ok(())
}

impl CsvConverter {
    fn convert_compact_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 启动紧凑CSV转换...");
        
        let base_timestamp_ns = self.extract_base_timestamp()?;
        println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
        
        let csv_file = File::create(output_file)?;
        let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buffered_writer);
        
        // 紧凑头部 - 确保字段数一致
        if include_gps {
            csv_writer.write_record(&[
                "timestamp_ns", "ch0", "ch1", "ch2",
                "lat", "lon", "alt", "speed", "heading", "sats", "hdop", "valid"
            ])?;
        } else {
            csv_writer.write_record(&["timestamp_ns", "ch0", "ch1", "ch2"])?;
        }
        
        self.parallel_convert_compact_csv(&mut csv_writer, base_timestamp_ns, include_gps)?;
        
        println!("✅ 紧凑CSV转换完成: {}", output_file);
        Ok(())
    }
    
    fn parallel_convert_compact_csv(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        // 加载GPS数据（如果需要）
        let gps_data = if include_gps {
            self.load_gps_data()?
        } else {
            Vec::new()
        };
        
        println!("🔄 开始紧凑CSV流式转换...");
        
        // 使用内存映射打开所有通道文件
        let mut mmaps = Vec::new();
        for channel_id in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, channel_id);
            let file = File::open(&file_path)?;
            let mmap = unsafe { MmapOptions::new().map(&file)? };
            mmaps.push(mmap);
        }
        
        let mut string_cache = StringCache::new();
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        // 计算最小文件大小
        let min_file_size = mmaps.iter()
            .map(|mmap| mmap.len())
            .min()
            .unwrap_or(0);
        
        let samples_per_file = min_file_size / self.bytes_per_sample;
        println!("📊 每个文件样本数: {}", samples_per_file);
        
        // 批量处理 - 大批次减少函数调用开销
        let batch_size = 50_000;
        let mut batch_records = Vec::with_capacity(batch_size);
        
        for sample_index in 0..samples_per_file {
            let timestamp_ns = base_timestamp_ns + sample_index as u128;
            
            // 直接从内存映射读取所有通道数据
            let mut samples = [0u32; 3];
            for (channel_id, mmap) in mmaps.iter().enumerate() {
                let offset = sample_index * self.bytes_per_sample;
                if offset + self.bytes_per_sample <= mmap.len() {
                    let sample_bytes = &mmap[offset..offset + self.bytes_per_sample];
                    samples[channel_id] = match self.bytes_per_sample {
                        2 => u16::from_le_bytes([sample_bytes[0], sample_bytes[1]]) as u32,
                        3 => {
                            (sample_bytes[0] as u32) |
                            ((sample_bytes[1] as u32) << 8) |
                            ((sample_bytes[2] as u32) << 16)
                        }
                        _ => 0,
                    };
                }
            }
            
            // 构建紧凑记录
            let mut record = Vec::with_capacity(if include_gps { 12 } else { 4 });
            record.push(timestamp_ns.to_string());
            
            // 添加通道数据 - 使用缓存
            for &sample in &samples {
                record.push(string_cache.get_or_format(sample).to_string());
            }
            
            // GPS数据 - 只有在include_gps为true时才添加
            if include_gps {
                if let Some(gps) = self.find_gps_for_timestamp(&gps_data, timestamp_ns) {
                    record.extend_from_slice(&[
                        format!("{:.6}", gps.latitude),
                        format!("{:.6}", gps.longitude),
                        format!("{:.1}", gps.altitude),
                        format!("{:.1}", gps.speed),
                        format!("{:.1}", gps.heading),
                        gps.satellites.to_string(),
                        format!("{:.1}", gps.hdop),
                        gps.valid.to_string(),
                    ]);
                } else {
                    // 没有GPS数据时填充默认值
                    record.extend_from_slice(&[
                        "0.0".to_string(), "0.0".to_string(), "0.0".to_string(),
                        "0.0".to_string(), "0.0".to_string(), "0".to_string(),
                        "0.0".to_string(), "0".to_string()
                    ]);
                }
            }
            
            batch_records.push(record);
            
            // 批量写入
            if batch_records.len() >= batch_size {
                for record in &batch_records {
                    csv_writer.write_record(record)?;
                }
                batch_records.clear();
                csv_writer.flush()?;
                
                total_samples += batch_size as u64;
                
                // 进度显示
                if total_samples % 500_000 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
        }
        
        // 写入剩余记录
        if !batch_records.is_empty() {
            for record in &batch_records {
                csv_writer.write_record(record)?;
            }
            total_samples += batch_records.len() as u64;
        }
        
        csv_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 紧凑CSV转换完成！");
        println!("📊 总样本数: {}", total_samples);
        println!("⏱️  总耗时: {:.2} 秒", total_time.as_secs_f64());
        println!("🚀 平均速度: {:.0}K样本/秒", total_samples as f64 / total_time.as_secs_f64() / 1000.0);
        
        Ok(())
    }
    
    // 加载GPS数据
    fn load_gps_data(&self) -> Result<Vec<GpsData>> {
        let gps_file_path = format!("{}/gps_data.bin", self.data_dir);
        
        if !Path::new(&gps_file_path).exists() {
            println!("ℹ️  GPS数据文件不存在: {}", gps_file_path);
            return Ok(Vec::new());
        }
        
        println!("📍 正在加载GPS数据: {}", gps_file_path);
        
        let mut gps_file = File::open(&gps_file_path)?;
        let mut buffer = Vec::new();
        gps_file.read_to_end(&mut buffer)?;
        
        let mut gps_data = Vec::new();
        let gps_record_size = std::mem::size_of::<GpsData>();
        
        for chunk in buffer.chunks_exact(gps_record_size) {
            if let Ok(gps) = self.parse_gps_chunk(chunk) {
                gps_data.push(gps);
            }
        }
        
        println!("📍 已加载 {} 条GPS记录", gps_data.len());
        Ok(gps_data)
    }
    
    // 解析GPS数据块
    fn parse_gps_chunk(&self, chunk: &[u8]) -> Result<GpsData> {
        if chunk.len() < std::mem::size_of::<GpsData>() {
            return Err(anyhow::anyhow!("GPS数据块大小不足"));
        }
        
        // 简化的GPS数据解析 - 根据实际格式调整
        let mut offset = 0;
        
        let timestamp = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let latitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let longitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let altitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let speed = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let heading = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let satellites = chunk[offset];
        offset += 1;
        
        let hdop = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let valid = chunk[offset];
        
        Ok(GpsData {
            timestamp,
            latitude,
            longitude,
            altitude,
            speed,
            heading,
            satellites,
            hdop,
            valid,
        })
    }
    
    // 查找时间戳对应的GPS数据
    fn find_gps_for_timestamp<'a>(&self, gps_data: &'a [GpsData], timestamp_ns: u128) -> Option<&'a GpsData> {
        let timestamp_sec = timestamp_ns as f64 / 1_000_000_000.0;
        
        // 简单的线性搜索 - 可以优化为二分搜索
        gps_data.iter()
            .min_by(|a, b| {
                let diff_a = (a.timestamp - timestamp_sec).abs();
                let diff_b = (b.timestamp - timestamp_sec).abs();
                diff_a.partial_cmp(&diff_b).unwrap_or(std::cmp::Ordering::Equal)
            })
            .filter(|gps| (gps.timestamp - timestamp_sec).abs() < 1.0) // 1秒内的GPS数据
    }
}

impl CsvConverter {
    fn convert_matlab_binary(&self, base_output_name: &str, include_gps: bool) -> Result<()> {
        println!("🚀 生成MATLAB兼容二进制格式...");
        
        let bin_file = format!("{}.bin", base_output_name);
        let matlab_script = format!("{}_load.m", base_output_name);
        let python_script = format!("{}_load.py", base_output_name);
        let info_file = format!("{}_info.txt", base_output_name);
        
        let base_timestamp_ns = self.extract_base_timestamp()?;
        println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
        
        // 1. 生成二进制数据文件
        let file = File::create(&bin_file)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        
        // 写入文件头
        writer.write_all(b"ADC_DATA")?;  // 8字节魔数
        writer.write_all(&1u32.to_le_bytes())?;  // 版本号
        writer.write_all(&self.sample_rate.to_le_bytes())?;  // 采样率
        writer.write_all(&3u32.to_le_bytes())?;  // 通道数
        writer.write_all(&base_timestamp_ns.to_le_bytes())?;  // 基础时间戳(8字节)
        writer.write_all(&(include_gps as u32).to_le_bytes())?;  // GPS标志
        
        self.parallel_convert_matlab_binary(&mut writer, base_timestamp_ns, include_gps)?;
        
        // 2-4. 生成脚本文件
        self.generate_all_scripts(&bin_file, &matlab_script, &python_script, &info_file, include_gps)?;
        
        println!("✅ MATLAB兼容文件生成完成:");
        println!("   📁 数据文件: {}", bin_file);
        println!("   📜 MATLAB脚本: {}", matlab_script);
        println!("   🐍 Python脚本: {}", python_script);
        println!("   📋 说明文件: {}", info_file);
        
        Ok(())
    }
}

impl CsvConverter {
    fn generate_all_scripts(
        &self,
        bin_file: &str,
        matlab_script: &str,
        python_script: &str,
        info_file: &str,
        include_gps: bool,
    ) -> Result<()> {
        // 生成MATLAB读取脚本
        let matlab_content = self.generate_matlab_script(bin_file, include_gps);
        std::fs::write(matlab_script, matlab_content)?;
        
        // 生成Python读取脚本
        let python_content = self.generate_python_script(bin_file, include_gps);
        std::fs::write(python_script, python_content)?;
        
        // 生成信息文件
        let info_content = self.generate_info_file(bin_file, include_gps);
        std::fs::write(info_file, info_content)?;
        
        Ok(())
    }
    
    fn generate_matlab_script(&self, bin_file: &str, include_gps: bool) -> String {
        let part1 = format!(r#"function data = load_adc_data()
%% MATLAB ADC数据读取脚本 - 自动生成
%% 文件: {}
%% 时间戳精度: 纳秒

    % 打开二进制文件
    fid = fopen('{}', 'rb');
    if fid == -1
        error('无法打开文件: {}');
    end
    
    try
        % 读取文件头
        magic = fread(fid, 8, 'char');
        if ~strcmp(char(magic'), 'ADC_DATA')
            error('无效的文件格式');
        end
        
        version = fread(fid, 1, 'uint32');
        sample_rate = fread(fid, 1, 'uint32');
        num_channels = fread(fid, 1, 'uint32');
        base_timestamp_ns = fread(fid, 1, 'uint64');
        has_gps = fread(fid, 1, 'uint32');
        
        fprintf('文件版本: %d\n', version);
        fprintf('采样率: %d Hz\n', sample_rate);
        fprintf('通道数: %d\n', num_channels);
        fprintf('基础时间戳: %d 纳秒\n', base_timestamp_ns);
"#, bin_file, bin_file, bin_file);

        let part2 = self.generate_matlab_script_part2();
        let part3 = self.generate_matlab_script_part3();

        format!("{}{}{}", part1, part2, part3)
    }
    
    fn generate_matlab_script_part2(&self) -> String {
        r#"        
        % 读取数据 (每行: timestamp_ns(8字节) + ch0(4字节) + ch1(4字节) + ch2(4字节))
        record_size = 8 + 4 * num_channels;  % 20字节/记录
        
        % 获取文件大小
        fseek(fid, 0, 'eof');
        file_size = ftell(fid);
        fseek(fid, 32, 'bof');  % 跳过头部
        
        data_size = file_size - 32;
        num_records = data_size / record_size;
        
        fprintf('预计记录数: %d\n', num_records);
        
        % 预分配数组
        timestamps = zeros(num_records, 1, 'uint64');
        ch0 = zeros(num_records, 1, 'uint32');
        ch1 = zeros(num_records, 1, 'uint32');
        ch2 = zeros(num_records, 1, 'uint32');
"#.to_string()
    }
    
    fn generate_matlab_script_part3(&self) -> String {
        r#"        
        % 批量读取数据
        batch_size = 10000;
        for i = 1:batch_size:num_records
            end_idx = min(i + batch_size - 1, num_records);
            batch_count = end_idx - i + 1;
            
            % 读取时间戳
            timestamps_batch = fread(fid, batch_count, 'uint64');
            timestamps(i:end_idx) = timestamps_batch;
            
            % 读取ADC数据
            adc_data = fread(fid, [3, batch_count], 'uint32');
            ch0(i:end_idx) = adc_data(1, :);
            ch1(i:end_idx) = adc_data(2, :);
            ch2(i:end_idx) = adc_data(3, :);
        end
        
        fclose(fid);
        
        % 转换时间戳为秒（保持纳秒精度）
        time_sec = double(timestamps) / 1e9;
        
        % 创建数据结构
        data = struct();
        data.timestamps_ns = timestamps;  % 原始纳秒时间戳
        data.time_sec = time_sec;         % 秒时间戳
        data.ch0 = ch0;
        data.ch1 = ch1;
        data.ch2 = ch2;
        data.sample_rate = sample_rate;
        data.base_timestamp_ns = base_timestamp_ns;
        
        fprintf('数据加载完成: %d 样本\n', length(ch0));
        fprintf('时间范围: %.6f - %.6f 秒\n', time_sec(1), time_sec(end));
        
        % 可选：绘制数据预览
        if nargout == 0
            figure('Name', 'ADC数据预览');
            
            % 只绘制前1000个点作为预览
            preview_count = min(1000, length(time_sec));
            t_preview = time_sec(1:preview_count);
            
            subplot(3,1,1);
            plot(t_preview, double(ch0(1:preview_count)));
            title('Channel 0'); ylabel('ADC值'); grid on;
            
            subplot(3,1,2);
            plot(t_preview, double(ch1(1:preview_count)));
            title('Channel 1'); ylabel('ADC值'); grid on;
            
            subplot(3,1,3);
            plot(t_preview, double(ch2(1:preview_count)));
            title('Channel 2'); ylabel('ADC值'); grid on;
            xlabel('时间 (秒)');
        end
        
    catch ME
        if fid ~= -1
            fclose(fid);
        end
        rethrow(ME);
    end
end

%% 使用示例:
%% data = load_adc_data();
%% plot(data.time_sec, double(data.ch0));
%% 
%% 频谱分析示例:
%% Y = fft(double(data.ch0));
%% f = (0:length(Y)-1) * data.sample_rate / length(Y);
%% plot(f(1:end/2), abs(Y(1:end/2)));
"#.to_string()
    }
}

impl CsvConverter {
    fn generate_python_script(&self, bin_file: &str, include_gps: bool) -> String {
        let part1 = format!(r#"#!/usr/bin/env python3
"""
Python ADC数据读取脚本 - 自动生成
文件: {}
时间戳精度: 纳秒
"""

import numpy as np
import struct
import matplotlib.pyplot as plt
from pathlib import Path

def load_adc_data(filename='{}'):
    """加载ADC二进制数据文件"""
    
    with open(filename, 'rb') as f:
        # 读取文件头
        magic = f.read(8)
        if magic != b'ADC_DATA':
            raise ValueError('无效的文件格式')
        
        version = struct.unpack('<I', f.read(4))[0]
        sample_rate = struct.unpack('<I', f.read(4))[0]
        num_channels = struct.unpack('<I', f.read(4))[0]
        base_timestamp_ns = struct.unpack('<Q', f.read(8))[0]
        has_gps = struct.unpack('<I', f.read(4))[0]
        
        print(f'文件版本: {{version}}')
        print(f'采样率: {{sample_rate}} Hz')
        print(f'通道数: {{num_channels}}')
        print(f'基础时间戳: {{base_timestamp_ns}} 纳秒')
"#, bin_file, bin_file);

        let part2 = r#"        
        # 计算数据大小
        f.seek(0, 2)  # 移到文件末尾
        file_size = f.tell()
        f.seek(32)    # 跳过32字节头部
        
        data_size = file_size - 32
        record_size = 8 + 4 * num_channels  # 20字节/记录
        num_records = data_size // record_size
        
        print(f'预计记录数: {num_records}')
        
        # 批量读取数据
        batch_size = 100000
        timestamps = []
        ch0_data = []
        ch1_data = []
        ch2_data = []
        
        for i in range(0, num_records, batch_size):
            batch_count = min(batch_size, num_records - i)
            
            # 读取批量数据
            batch_data = f.read(batch_count * record_size)
            
            # 解析数据
            for j in range(batch_count):
                offset = j * record_size
                timestamp = struct.unpack('<Q', batch_data[offset:offset+8])[0]
                ch0 = struct.unpack('<I', batch_data[offset+8:offset+12])[0]
                ch1 = struct.unpack('<I', batch_data[offset+12:offset+16])[0]
                ch2 = struct.unpack('<I', batch_data[offset+16:offset+20])[0]
                
                timestamps.append(timestamp)
                ch0_data.append(ch0)
                ch1_data.append(ch1)
                ch2_data.append(ch2)
            
            if (i + batch_count) % 500000 == 0:
                print(f'已读取: {i + batch_count} / {num_records} 样本')
"#;

        format!("{}{}", part1, part2)
    }
}

impl CsvConverter {
    fn generate_python_script_part2(&self) -> String {
        r#"    
    # 转换为numpy数组
    timestamps = np.array(timestamps, dtype=np.uint64)
    ch0_data = np.array(ch0_data, dtype=np.uint32)
    ch1_data = np.array(ch1_data, dtype=np.uint32)
    ch2_data = np.array(ch2_data, dtype=np.uint32)
    
    # 转换时间戳为秒
    time_sec = timestamps.astype(np.float64) / 1e9
    
    # 创建数据字典
    data = {
        'timestamps_ns': timestamps,
        'time_sec': time_sec,
        'ch0': ch0_data,
        'ch1': ch1_data,
        'ch2': ch2_data,
        'sample_rate': sample_rate,
        'base_timestamp_ns': base_timestamp_ns
    }
    
    print(f'数据加载完成: {len(ch0_data)} 样本')
    print(f'时间范围: {time_sec[0]:.6f} - {time_sec[-1]:.6f} 秒')
    
    return data

def plot_preview(data, max_points=1000):
    """绘制数据预览"""
    preview_count = min(max_points, len(data['time_sec']))
    t = data['time_sec'][:preview_count]
    
    fig, axes = plt.subplots(3, 1, figsize=(12, 8))
    fig.suptitle('ADC数据预览')
    
    axes[0].plot(t, data['ch0'][:preview_count])
    axes[0].set_title('Channel 0')
    axes[0].set_ylabel('ADC值')
    axes[0].grid(True)
    
    axes[1].plot(t, data['ch1'][:preview_count])
    axes[1].set_title('Channel 1')
    axes[1].set_ylabel('ADC值')
    axes[1].grid(True)
    
    axes[2].plot(t, data['ch2'][:preview_count])
    axes[2].set_title('Channel 2')
    axes[2].set_ylabel('ADC值')
    axes[2].set_xlabel('时间 (秒)')
    axes[2].grid(True)
    
    plt.tight_layout()
    plt.show()
"#.to_string()
    }
    
    fn generate_python_script_part3(&self) -> String {
        r#"
def fft_analysis(data, channel='ch0', max_freq=None):
    """频谱分析"""
    signal = data[channel]
    sample_rate = data['sample_rate']
    
    # 计算FFT
    Y = np.fft.fft(signal)
    freqs = np.fft.fftfreq(len(signal), 1/sample_rate)
    
    # 只取正频率部分
    positive_freqs = freqs[:len(freqs)//2]
    magnitude = np.abs(Y[:len(Y)//2])
    
    if max_freq:
        mask = positive_freqs <= max_freq
        positive_freqs = positive_freqs[mask]
        magnitude = magnitude[mask]
    
    plt.figure(figsize=(12, 6))
    plt.plot(positive_freqs, magnitude)
    plt.title(f'{channel.upper()} 频谱分析')
    plt.xlabel('频率 (Hz)')
    plt.ylabel('幅度')
    plt.grid(True)
    plt.show()
    
    return positive_freqs, magnitude

if __name__ == '__main__':
    # 使用示例
    print("加载ADC数据...")
    data = load_adc_data()
    
    print("\\n绘制数据预览...")
    plot_preview(data)
    
    print("\\n进行频谱分析...")
    freqs, mag = fft_analysis(data, 'ch0', max_freq=50000)  # 分析到50kHz
    
    print("\\n数据访问示例:")
    print("data['ch0']     - 通道0数据")
    print("data['time_sec'] - 时间戳(秒)")
    print("plot_preview(data) - 绘制预览")
    print("fft_analysis(data, 'ch1') - 频谱分析")
"#.to_string()
    }
}

impl CsvConverter {
    fn generate_info_file(&self, bin_file: &str, include_gps: bool) -> String {
        format!(r#"AD7982 ADC数据文件信息
========================

文件名: {}
生成时间: {}
数据格式: MATLAB兼容二进制格式

文件结构:
---------
头部 (32字节):
  - 魔数: "ADC_DATA" (8字节)
  - 版本: 1 (4字节, uint32)
  - 采样率: {} Hz (4字节, uint32)
  - 通道数: 3 (4字节, uint32)
  - 基础时间戳: {} 纳秒 (8字节, uint64)
  - GPS标志: {} (4字节, uint32)

数据部分 (每记录20字节):
  - 时间戳: 8字节 (uint64, 纳秒)
  - 通道0: 4字节 (uint32, ADC值)
  - 通道1: 4字节 (uint32, ADC值)
  - 通道2: 4字节 (uint32, ADC值)

使用方法:
---------
MATLAB: 
  >> data = load_adc_data();
  >> plot(data.time_sec, double(data.ch0));

Python:
  >>> data = load_adc_data()
  >>> plot_preview(data)
  >>> fft_analysis(data, 'ch0')

数据特征:
---------
- 采样率: {} MSPS (每通道)
- 总采样率: {} MSPS
- 数据精度: 18位 (AD7982)
- 时间戳精度: 纳秒级
- 文件大小: 约 {}MB/分钟

注意事项:
---------
1. 时间戳为绝对时间(纳秒)，可转换为相对时间
2. ADC值为原始数字量，需要根据参考电压转换为实际电压
3. 建议使用SSD存储以获得最佳性能
4. 大文件建议分批处理以节省内存

技术支持:
---------
项目: AD7982 IIO采集系统
版本: {}
"#, 
            bin_file,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.sample_rate,
            chrono::Local::now().timestamp_nanos(),
            if include_gps { "是" } else { "否" },
            self.sample_rate as f64 / 1_000_000.0,
            (self.sample_rate * 3) as f64 / 1_000_000.0,
            (self.sample_rate * 3 * 20) as f64 / 1_000_000.0 * 60.0 / 1_000_000.0,
            env!("CARGO_PKG_VERSION")
        )
    }
}

impl CsvConverter {
    fn estimate_output_size(&self, format: &OutputFormat, include_gps: bool) -> Result<f64> {
        // 计算总样本数
        let ch0_path = format!("{}/ch0_1msps_data.bin", self.data_dir);
        let file_size = std::fs::metadata(&ch0_path)?.len();
        let samples_per_channel = file_size / self.bytes_per_sample as u64;
        
        let size_gb = match format {
            OutputFormat::FullCsv => {
                // 完整CSV: timestamp_iso,timestamp_ns,ch0,ch1,ch2[,gps_fields]
                let base_record_size = if include_gps {
                    120  // 包含GPS字段的完整记录
                } else {
                    80   // 基础记录大小
                };
                (samples_per_channel * base_record_size as u64) as f64 / 1024.0 / 1024.0 / 1024.0
            },
            OutputFormat::CompactCsv => {
                // 紧凑CSV: timestamp_ns,ch0,ch1,ch2[,gps_fields]
                let base_record_size = if include_gps {
                    90   // 紧凑格式含GPS
                } else {
                    50   // 紧凑格式基础
                };
                (samples_per_channel * base_record_size as u64) as f64 / 1024.0 / 1024.0 / 1024.0
            },
            OutputFormat::MatlabBinary => {
                // 二进制: 8字节时间戳 + 3*4字节ADC = 20字节/样本
                let record_size = 20u64;
                let data_size = samples_per_channel * record_size;
                let header_size = 32u64;
                (data_size + header_size) as f64 / 1024.0 / 1024.0 / 1024.0
            },
            OutputFormat::Mat73 => {
                // MAT v7.3格式，包含压缩
                let uncompressed_size = samples_per_channel * 20;
                let compression_ratio = 0.6; // 约60%压缩率
                (uncompressed_size as f64 * compression_ratio) / 1024.0 / 1024.0 / 1024.0
            }
        };
        
        Ok(size_gb)
    }
}

impl CsvConverter {
    fn verify_data_alignment(&self) -> Result<()> {
        println!("🔍 验证数据对齐性...");
        
        let channels = ["ch0", "ch1", "ch2"];
        let mut file_sizes = Vec::new();
        
        for channel in &channels {
            let file_path = format!("{}/{}_1msps_data.bin", self.data_dir, channel);
            if let Ok(metadata) = std::fs::metadata(&file_path) {
                file_sizes.push(metadata.len());
            } else {
                return Err(anyhow::anyhow!("无法读取文件: {}", file_path));
            }
        }
        
        // 检查所有文件大小是否一致
        let first_size = file_sizes[0];
        for (i, &size) in file_sizes.iter().enumerate() {
            if size != first_size {
                println!("⚠️  通道{}文件大小不一致: {} vs {}", i, size, first_size);
            }
        }
        
        println!("✅ 数据对齐验证完成");
        Ok(())
    }
    
    fn parallel_convert_compact_csv(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        // 复用现有的并行转换逻辑，但使用紧凑格式
        self.parallel_convert_and_write(csv_writer, base_timestamp_ns, include_gps)
    }
    
    fn parallel_convert_matlab_binary(
        &self,
        writer: &mut BufWriter<File>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        println!("🔄 开始并行二进制转换...");
        
        let start_time = std::time::Instant::now();
        let mut total_samples = 0u64;
        
        // 打开所有通道文件
        let mut readers = Vec::new();
        for channel_id in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, channel_id);
            let file = File::open(&file_path)?;
            let mmap = unsafe { MmapOptions::new().map(&file)? };
            readers.push((channel_id, BinaryReader::new(mmap, self.bytes_per_sample)));
        }
        
        let mut sample_offset = 0u64;
        
        loop {
            // 同步读取所有通道
            let mut chunks = Vec::new();
            let mut all_eof = true;
            
            for (channel_id, reader) in readers.iter_mut() {
                if let Some(data) = reader.read_batch(MEGA_BATCH_SIZE) {
                    let samples = convert_samples_simd(data, self.bytes_per_sample);
                    if !samples.is_empty() {
                        chunks.push(DataChunk {
                            channel_id: *channel_id,
                            start_sample: sample_offset,
                            samples,
                        });
                        all_eof = false;
                    }
                }
            }
            
            if all_eof {
                break;
            }
            
            // 合并并写入二进制数据
            let merged_samples = Self::merge_channel_data(chunks)?;
            
            for (index, samples) in merged_samples {
                let timestamp_ns = base_timestamp_ns + index as u128;
                
                // 写入时间戳 (8字节)
                writer.write_all(&timestamp_ns.to_le_bytes())?;
                
                // 写入3个通道数据 (各4字节)
                for &sample in &samples {
                    writer.write_all(&sample.to_le_bytes())?;
                }
                
                total_samples += 1;
                
                // 进度显示
                if total_samples % 100_000 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
            
            sample_offset += MEGA_BATCH_SIZE as u64;
        }
        
        writer.flush()?;
        println!("\n✅ 二进制转换完成: {} 样本", total_samples);
        Ok(())
    }
    
    fn convert_mat73(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 生成MAT v7.3格式文件...");
        println!("⚠️  MAT v7.3格式需要MATLAB或Python scipy支持");
        
        // 由于MAT v7.3格式比较复杂，这里先生成二进制格式
        // 然后提供MATLAB脚本来转换为MAT格式
        let bin_file = format!("{}_temp.bin", output_file.trim_end_matches(".mat"));
        let matlab_script = format!("{}_to_mat.m", output_file.trim_end_matches(".mat"));
        
        // 1. 生成临时二进制文件
        self.convert_matlab_binary(&bin_file.trim_end_matches("_temp.bin"), include_gps)?;
        
        // 2. 生成MAT转换脚本
        let script_content = format!(r#"
%% 自动生成的MAT v7.3转换脚本
function convert_to_mat73()
    fprintf('正在转换为MAT v7.3格式...\n');
    
    % 加载二进制数据
    data = load_adc_data();
    
    % 保存为MAT v7.3格式 (支持压缩)
    save('{}', '-struct', 'data', '-v7.3', '-nocompression');
    
    fprintf('转换完成: {}\n');
    
    % 删除临时文件
    if exist('{}.bin', 'file')
        delete('{}.bin');
        fprintf('已删除临时文件\n');
    end
end

%% 运行转换
convert_to_mat73();
"#, output_file, output_file, bin_file.trim_end_matches("_temp"), bin_file.trim_end_matches("_temp"));
        
        std::fs::write(&matlab_script, script_content)?;
        
        println!("✅ MAT v7.3转换准备完成:");
        println!("   📁 临时数据: {}.bin", bin_file.trim_end_matches("_temp.bin"));
        println!("   📜 转换脚本: {}", matlab_script);
        println!("   💡 请在MATLAB中运行脚本完成转换");
        
        Ok(())
    }
}

// 二进制文件读取器（内存映射）
struct BinaryReader {
    mmap: memmap2::Mmap,
    position: usize,
    bytes_per_sample: usize,
}

impl BinaryReader {
    fn new(mmap: memmap2::Mmap, bytes_per_sample: usize) -> Self {
        Self {
            mmap,
            position: 0,
            bytes_per_sample,
        }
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

// GPS缓存结构
struct GpsCache {
    data: Vec<GpsData>,
    file: File,
    current_file_offset: u64,
    cache_size: usize,
    current_index: usize,
    eof_reached: bool,
}

impl GpsCache {
    fn new(gps_file_path: &str, cache_size: usize) -> Result<Self> {
        let file = File::open(gps_file_path)?;
        Ok(Self {
            data: Vec::with_capacity(cache_size),
            file,
            current_file_offset: 0,
            cache_size,
            current_index: 0,
            eof_reached: false,
        })
    }
    
    // 加载下一批GPS数据到缓存
    fn load_next_batch(&mut self) -> Result<()> {
        if self.eof_reached {
            return Ok(());
        }
        
        self.data.clear();
        self.current_index = 0;
        
        let gps_record_size = 71; // GpsData的字节大小
        let mut buffer = vec![0u8; self.cache_size * gps_record_size];
        
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(self.current_file_offset))?;
        let bytes_read = self.file.read(&mut buffer)?;
        
        if bytes_read == 0 {
            self.eof_reached = true;
            return Ok(());
        }
        
        // 解析读取的数据
        let records_read = bytes_read / gps_record_size;
        for i in 0..records_read {
            let start = i * gps_record_size;
            let end = start + gps_record_size;
            if end <= buffer.len() {
                let chunk = &buffer[start..end];
                if let Ok(gps_data) = self.parse_gps_chunk(chunk) {
                    self.data.push(gps_data);
                }
            }
        }
        
        self.current_file_offset += (records_read * gps_record_size) as u64;
        
        if bytes_read < buffer.len() {
            self.eof_reached = true;
        }
        
        println!("📍 GPS缓存加载: {} 条记录", self.data.len());
        Ok(())
    }
    
    // 获取当前GPS数据，如果时间戳匹配则推进索引
    fn get_gps_for_timestamp(&mut self, timestamp_ns: u128) -> Result<Option<&GpsData>> {
        // 检查是否需要加载新的缓存批次
        if self.current_index >= self.data.len() && !self.eof_reached {
            self.load_next_batch()?;
        }
        
        // 检查当前GPS数据是否匹配
        if self.current_index < self.data.len() {
            let current_gps = &self.data[self.current_index];
            if current_gps.timestamp_ns == timestamp_ns {
                self.current_index += 1;
                return Ok(Some(current_gps));
            }
            // 如果ADC时间戳超前，跳过过期的GPS数据
            while self.current_index < self.data.len() && 
                  self.data[self.current_index].timestamp_ns < timestamp_ns {
                self.current_index += 1;
            }
            
            // 再次检查是否匹配
            if self.current_index < self.data.len() && 
               self.data[self.current_index].timestamp_ns == timestamp_ns {
                self.current_index += 1;
                return Ok(Some(&self.data[self.current_index - 1]));
            }
        }
        
        Ok(None)
    }
    
    fn parse_gps_chunk(&self, chunk: &[u8]) -> Result<GpsData> {
        if chunk.len() < 71 {
            return Err(anyhow::anyhow!("GPS数据块大小不足"));
        }
        
        let mut offset = 0;
        
        let timestamp_ns = u128::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7],
            chunk[offset+8], chunk[offset+9], chunk[offset+10], chunk[offset+11],
            chunk[offset+12], chunk[offset+13], chunk[offset+14], chunk[offset+15]
        ]);
        offset += 16;
        
        let gps_time = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let latitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let longitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let altitude = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let speed = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let heading = f64::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3],
            chunk[offset+4], chunk[offset+5], chunk[offset+6], chunk[offset+7]
        ]);
        offset += 8;
        
        let satellites = chunk[offset];
        offset += 1;
        
        let hdop = f32::from_le_bytes([
            chunk[offset], chunk[offset+1], chunk[offset+2], chunk[offset+3]
        ]);
        offset += 4;
        
        let fix_quality = chunk[offset];
        offset += 1;
        
        let valid = chunk[offset];
        
        Ok(GpsData {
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
        })
    }
}
        let mut string_cache = StringCache::new();
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        // GPS索引跟踪 - 简化逻辑
        let mut gps_index = 0usize;
        
        // 计算最小文件大小
        let min_file_size = mmaps.iter()
            .map(|mmap| mmap.len())
            .min()
            .unwrap_or(0);
        
        let samples_per_file = min_file_size / self.bytes_per_sample;
        println!("📊 每个文件样本数: {}", samples_per_file);
        
        // 批量处理
        let batch_size = 50_000;
        let mut batch_records = Vec::with_capacity(batch_size);
        
        for sample_index in 0..samples_per_file {
            let timestamp_ns = base_timestamp_ns + sample_index as u128;
            
            // 直接从内存映射读取所有通道数据
            let mut samples = [0u32; 3];
            for (channel_id, mmap) in mmaps.iter().enumerate() {
                let offset = sample_index * self.bytes_per_sample;
                if offset + self.bytes_per_sample <= mmap.len() {
                    let sample_bytes = &mmap[offset..offset + self.bytes_per_sample];
                    samples[channel_id] = match self.bytes_per_sample {
                        2 => u16::from_le_bytes([sample_bytes[0], sample_bytes[1]]) as u32,
                        3 => {
                            (sample_bytes[0] as u32) |
                            ((sample_bytes[1] as u32) << 8) |
                            ((sample_bytes[2] as u32) << 16)
                        }
                        _ => 0,
                    };
                }
            }
            
            // 构建记录
            let mut record = Vec::with_capacity(if include_gps { 13 } else { 5 });
            record.push(timestamp_ns.to_string());
            record.push(sample_index.to_string());
            
            // 添加通道数据
            for &sample in &samples {
                record.push(string_cache.get_or_format(sample).to_string());
            }
            
            // GPS数据 - 超简单逻辑
            if include_gps {
                if gps_index < gps_data.len() && gps_data[gps_index].timestamp_ns == timestamp_ns {
                    let gps = &gps_data[gps_index];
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
                    gps_index += 1; // 移动到下一个GPS数据
                } else {
                    // 没有GPS数据时填充空值
                    record.extend_from_slice(&[
                        "".to_string(), "".to_string(), "".to_string(),
                        "".to_string(), "".to_string(), "".to_string(),
                        "".to_string(), "".to_string()
                    ]);
                }
            }
            
            batch_records.push(record);
            
            // 批量写入
            if batch_records.len() >= batch_size {
                for record in &batch_records {
                    csv_writer.write_record(record)?;
                }
                batch_records.clear();
                csv_writer.flush()?;
                
                total_samples += batch_size as u64;
                
                // 进度显示
                if total_samples % 500_000 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
        }
        
        // 写入剩余记录
        if !batch_records.is_empty() {
            for record in &batch_records {
                csv_writer.write_record(record)?;
            }
            total_samples += batch_records.len() as u64;
        }
        
        csv_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 流式转换完成！");
        println!("📊 总样本数: {}", total_samples);
        println!("⏱️  总耗时: {:.2} 秒", total_time.as_secs_f64());
        println!("🚀 平均速度: {:.0}K样本/秒", total_samples as f64 / total_time.as_secs_f64() / 1000.0);
        
        Ok(())
    }
}




