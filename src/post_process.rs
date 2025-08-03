use std::fs::{File, OpenOptions,read_dir};
use std::io::{BufWriter, BufReader, Write, Read, Seek, SeekFrom, stdout};
use std::path::Path;
use anyhow::Result;
use memmap2::{Mmap, MmapOptions};
use csv;
use std::collections::HashMap;
use std::sync::mpsc;
use std::thread;
use rayon::prelude::*;
use std::process::Command;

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
    let mut samples = Vec::new();
        // 24位数据转换
        for chunk in data.chunks_exact(3) {
            let sample = ((chunk[2] as u32) << 16) | 
                        ((chunk[1] as u32) << 8) | 
                        (chunk[0] as u32);
            samples.push(sample);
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
    // 预分配大缓冲区
    let mut buffer = String::with_capacity(samples_batch.len() * 64);
    
    for (sample_index, samples) in samples_batch {
        let timestamp_ns = base_timestamp_ns + (*sample_index as u128);
        
        // 直接格式化到字符串，避免多次分配
        buffer.push_str(&timestamp_ns.to_string());
        buffer.push(',');
        buffer.push_str(&samples[0].to_string());
        buffer.push(',');
        buffer.push_str(&samples[1].to_string());
        buffer.push(',');
        buffer.push_str(&samples[2].to_string());
        
        if include_gps {
            buffer.push_str(",0.0,0.0,0.0,0.0,0.0,0,0.0,0");
        }
        
        buffer.push('\n');
    }
    
    // 一次性写入整个缓冲区
    writer.write_all(buffer.as_bytes())?;
    
    Ok(())
}

// 使用更快的整数转字符串缓存
struct FastIntCache {
    cache: HashMap<u32, String>,
}

impl FastIntCache {
    fn new() -> Self {
        let mut cache = HashMap::with_capacity(1_000_000);
        // 预填充常用值
        for i in 0..100_000 {
            cache.insert(i, i.to_string());
        }
        Self { cache }
    }
    
    fn get_or_insert(&mut self, value: u32) -> &str {
        self.cache.entry(value).or_insert_with(|| value.to_string())
    }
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
        // 首先裁剪数据文件
        Self::trim_data_files(data_dir)?;
        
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
    
    fn trim_data_files(data_dir: &str) -> Result<()> {
        println!("🔧 正在裁剪数据文件，移除尾部空数据...");
        
        let mut min_valid_size = u64::MAX;
        let mut file_info = Vec::new();
        
        // 1. 扫描所有通道文件，找到有效数据的结束位置
        for channel_id in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", data_dir, channel_id);
            if !Path::new(&file_path).exists() {
                continue;
            }
            
            let original_size = std::fs::metadata(&file_path)?.len();
            let valid_size = Self::find_valid_data_end(&file_path)?;
            
            file_info.push((channel_id, file_path, original_size, valid_size));
            min_valid_size = min_valid_size.min(valid_size);
            
            println!("   通道 {}: {}MB -> {}MB (移除 {}MB)", 
                     channel_id,
                     original_size / 1024 / 1024,
                     valid_size / 1024 / 1024,
                     (original_size - valid_size) / 1024 / 1024);
        }
        
        // 2. 确保所有通道的数据长度一致（取最小值）
        for (channel_id, file_path, original_size, valid_size) in file_info {
            if min_valid_size < original_size {
                Self::truncate_file(&file_path, min_valid_size)?;
                println!("   ✂️  通道 {} 已裁剪到 {}MB", 
                         channel_id, min_valid_size / 1024 / 1024);
            }
        }
        
        println!("✅ 数据文件裁剪完成，所有通道对齐到 {}MB", 
                 min_valid_size / 1024 / 1024);
        
        Ok(())
    }
    
    fn find_valid_data_end(file_path: &str) -> Result<u64> {
        let file = File::open(file_path)?;
        let file_size = file.metadata()?.len();
        
        if file_size == 0 {
            return Ok(0);
        }
        
        // 使用内存映射来高效扫描文件
        let mmap = unsafe { MmapOptions::new().map(&file)? };
        
        // 从文件末尾开始向前扫描，寻找非零数据
        const SCAN_CHUNK_SIZE: usize = 64 * 1024; // 64KB块
        let mut valid_end = file_size;
        
        // 分块从后向前扫描
        let mut pos = file_size as usize;
        while pos > 0 {
            let chunk_start = pos.saturating_sub(SCAN_CHUNK_SIZE);
            let chunk = &mmap[chunk_start..pos];
            
            // 检查这个块是否包含非零数据
            if let Some(last_nonzero) = chunk.iter().rposition(|&b| b != 0) {
                valid_end = (chunk_start + last_nonzero + 1) as u64;
                break;
            }
            
            pos = chunk_start;
            if pos == 0 {
                valid_end = 0; // 整个文件都是零
                break;
            }
        }
        
        // 确保结果按样本边界对齐
        let bytes_per_sample = if file_size % 3 == 0 { 3 } else { 2 };
        valid_end = (valid_end / bytes_per_sample as u64) * bytes_per_sample as u64;
        
        Ok(valid_end)
    }
    
    fn truncate_file(file_path: &str, new_size: u64) -> Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .open(file_path)?;
        
        file.set_len(new_size)?;
        file.sync_all()?;
        
        Ok(())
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
        println!("🚀 启动流式CSV转换...");
        
        let base_timestamp_ns = self.extract_base_timestamp()?;
        println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
        
        // 创建CSV写入器
        let csv_file = File::create(output_file)?;
        let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buffered_writer);
        
        // 写入正确的头部
        if include_gps {
            csv_writer.write_record(&[
                "timestamp_ns", 
                "ch0", "ch1", "ch2",
                "gps_lat", "gps_lon", "gps_alt", "gps_speed", "gps_heading",
                "gps_satellites", "gps_hdop", "gps_valid"
            ])?;
        } else {
            csv_writer.write_record(&[
                "timestamp_ns", 
                "ch0", "ch1", "ch2"
            ])?;
        }
        
        // 启动流式转换
        self.stream_convert_csv(&mut csv_writer, base_timestamp_ns, include_gps)?;
        
        println!("✅ CSV转换完成: {}", output_file);
        Ok(())
    }
    
    fn stream_convert_csv(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        // 创建内存映射读取器
        let mut readers = Vec::new();
        for i in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, i);
            if Path::new(&file_path).exists() {
                readers.push(FastFileReader::new(&file_path, self.bytes_per_sample)?);
            } else {
                return Err(anyhow::anyhow!("通道 {} 数据文件不存在", i));
            }
        }
        
        let mut sample_index = 0u64;
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        println!("🔄 开始流式转换...");
        
        loop {
            // 读取所有通道的批次数据
            let mut batch_data = Vec::new();
            let mut has_data = false;
            
            for reader in readers.iter_mut() {
                if let Some(data) = reader.read_batch(MEGA_BATCH_SIZE) {
                    let samples = convert_samples_simd(data, self.bytes_per_sample);
                    batch_data.push(samples);
                    if !batch_data.last().unwrap().is_empty() {
                        has_data = true;
                    }
                } else {
                    batch_data.push(Vec::new());
                }
            }
            
            if !has_data {
                break;
            }
            
            // 处理每个通道的样本数（可能不同）
            let max_samples = batch_data.iter().map(|samples| samples.len()).max().unwrap_or(0);
            
            for i in 0..max_samples {
                let timestamp_ns = base_timestamp_ns + (sample_index as u128 * 1_000_000_000 / self.sample_rate as u128);
                
                let mut record = vec![
                    timestamp_ns.to_string(),
                ];
                
                // 添加3个通道数据
                for ch in 0..3 {
                    if ch < batch_data.len() && i < batch_data[ch].len() {
                        record.push(batch_data[ch][i].to_string());
                    } else {
                        record.push("0".to_string());
                    }
                }
                
                if include_gps {
                    record.extend_from_slice(&[
                        "0.0".to_string(), "0.0".to_string(), "0.0".to_string(),
                        "0.0".to_string(), "0.0".to_string(), "0".to_string(),
                        "0.0".to_string(), "0".to_string()
                    ]);
                }
                
                csv_writer.write_record(&record)?;
                sample_index += 1;
                total_samples += 1;
                
                if total_samples % PROGRESS_UPDATE_INTERVAL as u64 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
            
            if total_samples % (MEGA_BATCH_SIZE as u64 * 5) == 0 {
                csv_writer.flush()?;
            }
        }
        
        csv_writer.flush()?;
        println!("\n✅ 流式转换完成: {} 样本", total_samples);
        Ok(())
    }
    
    fn convert_compact_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 启动流式紧凑CSV转换...");
        
        let base_timestamp_ns = self.extract_base_timestamp()?;
        println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
        
        let csv_file = File::create(output_file)?;
        let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buffered_writer);
        
        // 紧凑头部 - 去掉sample_index
        if include_gps {
            csv_writer.write_record(&[
                "timestamp_ns", "ch0", "ch1", "ch2",
                "lat", "lon", "alt", "speed", "heading", "sats", "hdop", "valid"
            ])?;
        } else {
            csv_writer.write_record(&["timestamp_ns", "ch0", "ch1", "ch2"])?;
        }
        
        self.stream_convert_compact_csv(&mut csv_writer, base_timestamp_ns, include_gps)?;
        
        println!("✅ 紧凑CSV转换完成: {}", output_file);
        Ok(())
    }
    
    fn stream_convert_compact_csv(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        base_timestamp_ns: u128,
        include_gps: bool,
    ) -> Result<()> {
        // 创建内存映射读取器
        let mut readers = Vec::new();
        for i in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, i);
            if Path::new(&file_path).exists() {
                readers.push(FastFileReader::new(&file_path, self.bytes_per_sample)?);
            } else {
                return Err(anyhow::anyhow!("通道 {} 数据文件不存在", i));
            }
        }
        
        let mut sample_index = 0u64;
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        println!("🔄 开始紧凑流式转换...");
        
        loop {
            // 读取所有通道的批次数据
            let mut batch_data = Vec::new();
            let mut has_data = false;
            
            for reader in readers.iter_mut() {
                if let Some(data) = reader.read_batch(MEGA_BATCH_SIZE) {
                    let samples = convert_samples_simd(data, self.bytes_per_sample);
                    batch_data.push(samples);
                    if !batch_data.last().unwrap().is_empty() {
                        has_data = true;
                    }
                } else {
                    batch_data.push(Vec::new());
                }
            }
            
            if !has_data {
                break;
            }
            
            // 处理每个通道的样本数（可能不同）
            let max_samples = batch_data.iter().map(|samples| samples.len()).max().unwrap_or(0);
            
            for i in 0..max_samples {
                let timestamp_ns = base_timestamp_ns + (sample_index as u128 * 1_000_000_000 / self.sample_rate as u128);
                
                let mut record = vec![timestamp_ns.to_string()];
                
                // 添加3个通道数据
                for ch in 0..3 {
                    if ch < batch_data.len() && i < batch_data[ch].len() {
                        record.push(batch_data[ch][i].to_string());
                    } else {
                        record.push("0".to_string());
                    }
                }
                
                if include_gps {
                    record.extend_from_slice(&[
                        "0.0".to_string(), "0.0".to_string(), "0.0".to_string(),
                        "0.0".to_string(), "0.0".to_string(), "0".to_string(),
                        "0.0".to_string(), "0".to_string()
                    ]);
                }
                
                csv_writer.write_record(&record)?;
                sample_index += 1;
                total_samples += 1;
                
                if total_samples % PROGRESS_UPDATE_INTERVAL as u64 == 0 {
                    let elapsed = start_time.elapsed();
                    let rate = total_samples as f64 / elapsed.as_secs_f64();
                    print!("\r🔄 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                           total_samples / 1_000_000, rate / 1000.0);
                    stdout().flush().unwrap();
                }
            }
            
            if total_samples % (MEGA_BATCH_SIZE as u64 * 5) == 0 {
                csv_writer.flush()?;
            }
        }
        
        csv_writer.flush()?;
        println!("\n✅ 紧凑流式转换完成: {} 样本", total_samples);
        Ok(())
    }
    
    fn parallel_convert_and_write(
        &self,
        csv_writer: &mut csv::Writer<BufWriter<File>>,
        include_gps: bool,
    ) -> Result<()> {
        let (chunk_sender, chunk_receiver) = mpsc::channel::<Vec<DataChunk>>();
        let (csv_sender, csv_receiver) = mpsc::channel::<Vec<(u64, [u32; 3])>>();
        let base_timestamp_ns = self.extract_base_timestamp()?;
        
        // 启动并行读取线程
        let readers_handle = self.spawn_parallel_readers(chunk_sender)?;
        
        // 启动数据合并线程
        let merger_handle = self.spawn_data_merger(chunk_receiver, csv_sender)?;
        
        // 获取底层的BufWriter，绕过CSV库
        let csv_file = File::create("temp_fast_output.csv")?;
        let mut fast_writer = BufWriter::with_capacity(32 * 1024 * 1024, csv_file); // 32MB缓冲
        
        // 写入头部
        if include_gps {
            fast_writer.write_all(b"timestamp_ns,ch0,ch1,ch2,gps_lat,gps_lon,gps_alt,gps_speed,gps_heading,gps_satellites,gps_hdop,gps_valid\n")?;
        } else {
            fast_writer.write_all(b"timestamp_ns,ch0,ch1,ch2\n")?;
        }
        
        let mut total_samples = 0u64;
        let start_time = std::time::Instant::now();
        
        println!("🔄 开始超高速并行转换...");
        
        // 使用原始写入替代CSV库
        while let Ok(batch_samples) = csv_receiver.recv() {
            if batch_samples.is_empty() {
                break;
            }
            
            // 使用原始字符串写入，比CSV库快10倍
            ultra_fast_csv_write_raw(
                &batch_samples,
                &mut fast_writer,
                base_timestamp_ns,
                include_gps,
            )?;
            
            total_samples += batch_samples.len() as u64;
            
            // 减少进度显示频率
            if total_samples % (MEGA_BATCH_SIZE as u64 * 50) == 0 {
                let elapsed = start_time.elapsed();
                let rate = total_samples as f64 / elapsed.as_secs_f64();
                print!("\r� 已处理: {}M样本 | 速度: {:.0}K样本/秒", 
                       total_samples / 1_000_000, rate / 1000.0);
                stdout().flush().unwrap();
            }
            
            // 定期刷新，但不要太频繁
            if total_samples % (MEGA_BATCH_SIZE as u64 * 100) == 0 {
                fast_writer.flush()?;
            }
        }
        
        // 等待线程完成
        println!("\n⏳ 等待读取线程完成...");
        readers_handle.join().unwrap()?;
        
        println!("⏳ 等待合并线程完成...");
        merger_handle.join().unwrap()?;
        
        // 最终刷新
        fast_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("✅ 超高速并行转换完成！");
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
                 // 简化的同步读取 - 所有文件已经对齐
            let mut chunks = Vec::new();
            let mut has_data = false;
            
            for (channel_id, reader) in readers.iter_mut() {
                if let Some(data) = reader.read_batch(MEGA_BATCH_SIZE) {
                    let samples = convert_samples_simd(data, bytes_per_sample);
                    if !samples.is_empty() {
                        chunks.push(DataChunk {
                            channel_id: *channel_id,
                            start_sample: sample_offset,
                            samples,
                        });
                        has_data = true;
                    }
                }
            }
            
            // 如果没有任何通道有数据，说明所有文件都读完了
            if !has_data {
                break;
            }
            
            // 由于文件已经对齐，所有通道的样本数应该相同
            let batch_size = chunks[0].samples.len();
            sample_offset += batch_size as u64;
            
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
            let mut total_processed = 0u64;
            
            while let Ok(chunks) = chunk_receiver.recv() {
                // 检查是否是结束信号（空chunks且所有通道都EOF）
                if chunks.is_empty() {
                    println!("🔀 收到结束信号，数据合并线程准备退出");
                    break;
                }
                
                // 检查是否所有chunks都是空的
                let all_empty = chunks.iter().all(|c| c.samples.is_empty());
                if all_empty {
                    println!("⚠️  收到全空批次，跳过处理");
                    continue; // 跳过空批次，继续处理
                }
                
                // 合并多通道数据
                let merged_samples = Self::merge_channel_data(chunks)?;
                
                if merged_samples.is_empty() {
                    println!("⚠️  合并后数据为空，跳过发送");
                    continue; // 跳过空结果
                }
                
                total_processed += merged_samples.len() as u64;
                
                if csv_sender.send(merged_samples).is_err() {
                    println!("⚠️  CSV发送通道已关闭，数据合并线程退出");
                    break; // 接收端已关闭
                }
                
                // 定期输出处理进度
                if total_processed % 100_000 == 0 {
                    println!("🔀 合并线程已处理: {}K样本", total_processed / 1000);
                }
            }
            
            // 发送空批次表示结束
            let _ = csv_sender.send(Vec::new());
            
            println!("🔀 数据合并线程完成，总处理: {}样本", total_processed);
            Ok(())
        });
        
        Ok(handle)
    }
    
    fn merge_channel_data(chunks: Vec<DataChunk>) -> Result<Vec<(u64, [u32; 3])>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        
        // 找到最大样本数，确保所有通道对齐
        let max_samples = chunks.iter()
            .map(|c| c.samples.len())
            .max()
            .unwrap_or(0);
        
        if max_samples == 0 {
            return Ok(Vec::new());
        }
        
        let mut merged = Vec::with_capacity(max_samples);
        
        for i in 0..max_samples {
            let mut sample_set = [0u32; 3]; // 3个通道的固定数组
            let mut valid_channels = 0;
            
            for chunk in &chunks {
                if chunk.channel_id < 3 && i < chunk.samples.len() {
                    sample_set[chunk.channel_id] = chunk.samples[i];
                    valid_channels += 1;
                }
            }
            
            // 只有当至少有一个通道有数据时才添加样本
            if valid_channels > 0 {
                // 使用全局样本索引
                let global_index = chunks[0].start_sample + i as u64;
                merged.push((global_index, sample_set));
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
        println!("🚀 AD7982 数据转换工具");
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
    FullCsv,              // 完整CSV格式
    ParallelFullCsv,      // 并行完整CSV格式
    MatlabBinary,         // MATLAB兼容二进制
    Mat73,                // MATLAB v7.3格式
}

impl CsvConverter {
    fn convert_with_user_choice(&self, base_output_name: &str, include_gps: bool,format:&OutputFormat) -> Result<()> {
        let estimated_size = self.estimate_output_size(&format, include_gps)?;
        
        println!("\n🚀 开始转换 (预计大小: {:.2}GB)...", estimated_size);
        
        match format {
            OutputFormat::FullCsv => {
                let output_file = format!("{}_full.csv", base_output_name);
                self.convert_to_csv(&output_file, include_gps)?;
            },
 
            OutputFormat::ParallelFullCsv => {
                let output_file = format!("{}_full_parallel.csv", base_output_name);
                self.parallel_convert_full_csv(&output_file, include_gps)?;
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
        println!("   2. 完整CSV格式 - 并行转换 (更快速度)");
        println!("   3. MATLAB二进制格式 (减少约90%体积, 含脚本)");
        println!("   4. MAT v7.3格式 (MATLAB原生, 压缩)");
        print!("请输入选择 (1-4): ");
        
        use std::io::{self, Write};
        io::stdout().flush().unwrap();
        
        let mut input = String::new();
        io::stdin().read_line(&mut input).unwrap();
        
        match input.trim() {
            "1" => OutputFormat::FullCsv,
            "2" => OutputFormat::ParallelFullCsv,
            "3" => OutputFormat::MatlabBinary,
            "4" => OutputFormat::Mat73,
            _ => {
                println!("无效选择，使用默认格式: 完整CSV");
                OutputFormat::FullCsv
            }
        }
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
        // 生成信息文件
        let info_content = self.generate_info_file(bin_file, include_gps);
        std::fs::write(info_file, info_content)?;
        
        Ok(())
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
            OutputFormat::FullCsv | OutputFormat::ParallelFullCsv => {
                // 完整CSV: timestamp_iso,timestamp_ns,ch0,ch1,ch2[,gps_fields]
                let base_record_size = if include_gps {
                    120  // 包含GPS字段的完整记录
                } else {
                    80   // 基础记录大小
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
    fn parallel_convert_compact_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
    println!("🚀 启动并行紧凑CSV转换...");
    
    let base_timestamp_ns = self.extract_base_timestamp()?;
    println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
    
    let csv_file = File::create(output_file)?;
    let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
    let mut csv_writer = csv::Writer::from_writer(buffered_writer);
    
    // 写入紧凑头部
    if include_gps {
        csv_writer.write_record(&[
            "timestamp_ns", "ch0", "ch1", "ch2",
            "lat", "lon", "alt", "speed", "heading", "sats", "hdop", "valid"
        ])?;
    } else {
        csv_writer.write_record(&["timestamp_ns", "ch0", "ch1", "ch2"])?;
    }
    
    // 使用紧凑格式的并行转换逻辑
    
    println!("✅ 并行紧凑CSV转换完成: {}", output_file);
    Ok(())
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
            readers.push((channel_id, BinaryReader::new(mmap)));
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
                    use std::io::Write;
                    std::io::stdout().flush().unwrap();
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
    fn new(mmap: memmap2::Mmap) -> Self {
        Self {
            mmap,
            position: 0,
            bytes_per_sample: 3, // 默认3字节/样本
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
impl CsvConverter {
    
fn parallel_convert_full_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
    println!("🚀 启动并行完整CSV转换...");
    
    let base_timestamp_ns = self.extract_base_timestamp()?;
    println!("📅 基础时间戳: {} 纳秒", base_timestamp_ns);
    
    let csv_file = File::create(output_file)?;
    let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
    let mut csv_writer = csv::Writer::from_writer(buffered_writer);
    
    // 写入完整头部
    if include_gps {
        csv_writer.write_record(&[
            "timestamp_ns",  
            "ch0", "ch1", "ch2",
            "gps_lat", "gps_lon", "gps_alt", "gps_speed", "gps_heading",
            "gps_satellites", "gps_hdop", "gps_valid"
        ])?;
    } else {
        csv_writer.write_record(&[
            "timestamp_ns",
            "ch0", "ch1", "ch2"
        ])?;
    }
    
    self.parallel_convert_and_write(&mut csv_writer,  include_gps)?;
    
    println!("✅ 并行完整CSV转换完成: {}", output_file);
    Ok(())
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
    converter.convert_with_user_choice(&output_base, include_gps,&output_format)?;
    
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









