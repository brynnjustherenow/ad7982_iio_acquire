use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write, Read, Seek, SeekFrom, stdout};
use std::path::Path;
use anyhow::Result;
use memmap2::MmapOptions;
use csv;
use std::collections::HashMap;
use rayon::prelude::*;
use std::sync::mpsc;
use std::thread;

// 从main.rs导入GpsData结构
use crate::{GpsData};

const MEGA_BATCH_SIZE: usize = 1_000_000;

// 字符串缓存，避免重复格式化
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

// CSV转换器
pub struct CsvConverter {
    data_dir: String,
    sample_rate: u32,
    bytes_per_sample: usize,
}

impl CsvConverter {
    pub fn new(data_dir: String, sample_rate: u32, bytes_per_sample: usize) -> Self {
        Self {
            data_dir,
            sample_rate,
            bytes_per_sample,
        }
    }
    
    pub fn convert_to_csv(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 开始转换为CSV格式: {}", output_file);
        
        let csv_file = File::create(output_file)?;
        let buf_writer = BufWriter::with_capacity(8 * 1024 * 1024, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buf_writer);
        
        // 写入CSV头部
        let headers = if include_gps {
            vec![
                "timestamp_ns", "sample_index", "ch0", "ch1", "ch2",
                "latitude", "longitude", "altitude", "speed", "heading",
                "satellites", "hdop", "valid"
            ]
        } else {
            vec!["timestamp_ns", "sample_index", "ch0", "ch1", "ch2"]
        };
        csv_writer.write_record(&headers)?;
        
        // 计算基准时间戳
        let base_timestamp_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        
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

// 数据块结构
struct DataChunk {
    channel_id: usize,
    start_sample: u64,
    samples: Vec<u32>,
}

// SIMD优化的样本转换函数
fn convert_samples_simd(data: &[u8], bytes_per_sample: usize) -> Vec<u32> {
    let sample_count = data.len() / bytes_per_sample;
    let mut samples = Vec::with_capacity(sample_count);
    
    for i in 0..sample_count {
        let offset = i * bytes_per_sample;
        let sample = match bytes_per_sample {
            2 => {
                u16::from_le_bytes([data[offset], data[offset + 1]]) as u32
            }
            3 => {
                (data[offset] as u32) |
                ((data[offset + 1] as u32) << 8) |
                ((data[offset + 2] as u32) << 16)
            }
            _ => 0,
        };
        samples.push(sample);
    }
    
    samples
}

// 输出格式枚举
#[derive(Debug, Clone)]
pub enum OutputFormat {
    FullCsv,
    CompactCsv,
    MatlabBinary,
    Mat73,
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
                // MAT v7.3格式大小估算
                let record_size = 20u64;
                let data_size = samples_per_channel * record_size;
                (data_size as f64 * 1.2) / 1024.0 / 1024.0 / 1024.0  // 考虑压缩和元数据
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

impl CsvConverter {
    fn generate_matlab_script(&self, bin_file: &str) -> String {
        format!(r#"function data = load_adc_data()
%% 加载AD7982 ADC数据
%% 文件: {}
%% 生成时间: {}

fprintf('正在加载ADC数据...\n');

% 打开二进制文件
fid = fopen('{}', 'rb');
if fid == -1
    error('无法打开文件: {}');
end

try
    % 读取文件头 (32字节)
    magic = fread(fid, 8, 'char=>char')';
    if ~strcmp(magic, 'ADC_DATA')
        error('文件格式错误: 魔数不匹配');
    end
    
    version = fread(fid, 1, 'uint32');
    sample_rate = fread(fid, 1, 'uint32');
    num_channels = fread(fid, 1, 'uint32');
    base_timestamp = fread(fid, 1, 'uint64');
    gps_flag = fread(fid, 1, 'uint32');
    
    fprintf('文件版本: %d\n', version);
    fprintf('采样率: %d Hz\n', sample_rate);
    fprintf('通道数: %d\n', num_channels);
    fprintf('GPS数据: %s\n', if gps_flag, 'Yes', 'No');
    
    % 计算数据记录数
    current_pos = ftell(fid);
    fseek(fid, 0, 'eof');
    file_size = ftell(fid);
    fseek(fid, current_pos, 'bof');
    
    record_size = 20; % 8字节时间戳 + 3*4字节ADC
    num_records = (file_size - current_pos) / record_size;
    
    fprintf('数据记录数: %d\n', num_records);
    
    % 预分配数组
    timestamps = zeros(num_records, 1, 'uint64');
    ch0 = zeros(num_records, 1, 'uint32');
    ch1 = zeros(num_records, 1, 'uint32');
    ch2 = zeros(num_records, 1, 'uint32');
    
    % 批量读取数据
    batch_size = 100000;
    for i = 1:batch_size:num_records
        end_idx = min(i + batch_size - 1, num_records);
        batch_count = end_idx - i + 1;
        
        % 读取批次数据
        raw_data = fread(fid, batch_count * 5, 'uint32');
        if length(raw_data) < batch_count * 5
            warning('数据读取不完整');
            break;
        end
        
        % 重新整形数据
        raw_data = reshape(raw_data, 5, batch_count)';
        
        % 分离时间戳和ADC数据
        timestamps(i:end_idx) = raw_data(:, 1) + raw_data(:, 2) * 2^32;
        ch0(i:end_idx) = raw_data(:, 3);
        ch1(i:end_idx) = raw_data(:, 4);
        ch2(i:end_idx) = raw_data(:, 5);
        
        if mod(i, 500000) == 1
            fprintf('已读取: %.1f%%\n', (end_idx/num_records)*100);
        end
    end
    
    fclose(fid);
    
    % 转换时间戳为相对时间(秒)
    time_sec = double(timestamps - timestamps(1)) / 1e9;
    
    % 构建返回结构
    data.timestamps_ns = timestamps;
    data.time_sec = time_sec;
    data.ch0 = ch0;
    data.ch1 = ch1;
    data.ch2 = ch2;
    data.sample_rate = sample_rate;
    data.num_samples = length(timestamps);
    
    fprintf('✅ 数据加载完成!\n');
    fprintf('📊 样本数: %d\n', data.num_samples);
    fprintf('⏱️  时长: %.2f 秒\n', time_sec(end));
    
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
%% title('Channel 0 ADC Data');
%% xlabel('Time (seconds)');
%% ylabel('ADC Value');
"#, 
            bin_file,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            bin_file,
            bin_file
        )
    }
    
    fn generate_python_script(&self, bin_file: &str) -> String {
        let part1 = self.generate_python_script_part1(bin_file);
        let part2 = self.generate_python_script_part2();
        let part3 = self.generate_python_script_part3();
        
        format!("{}{}{}", part1, part2, part3)
    }
    
    fn generate_python_script_part1(&self, bin_file: &str) -> String {
        format!(r#"#!/usr/bin/env python3
"""
AD7982 ADC数据加载器
文件: {}
生成时间: {}
"""

import numpy as np
import matplotlib.pyplot as plt
import struct
from pathlib import Path

def load_adc_data(filename="{}"):
    """加载AD7982 ADC二进制数据"""
    
    print(f"正在加载ADC数据: {{filename}}")
    
    with open(filename, "rb") as f:
        # 读取文件头 (32字节)
        magic = f.read(8).decode("ascii")
        if magic != "ADC_DATA":
            raise ValueError(f"文件格式错误: 魔数 '{{magic}}' != 'ADC_DATA'")
        
        version = struct.unpack("<I", f.read(4))[0]
        sample_rate = struct.unpack("<I", f.read(4))[0]
        num_channels = struct.unpack("<I", f.read(4))[0]
        base_timestamp = struct.unpack("<Q", f.read(8))[0]
        gps_flag = struct.unpack("<I", f.read(4))[0]
        
        print(f"文件版本: {{version}}")
        print(f"采样率: {{sample_rate}} Hz")
        print(f"通道数: {{num_channels}}")
        print(f"GPS数据: {{'Yes' if gps_flag else 'No'}}")
        
        # 计算数据记录数
        current_pos = f.tell()
        f.seek(0, 2)  # 移到文件末尾
        file_size = f.tell()
        f.seek(current_pos)  # 回到数据开始位置
        
        record_size = 20  # 8字节时间戳 + 3*4字节ADC
        num_records = (file_size - current_pos) // record_size
        
        print(f"数据记录数: {{num_records}}")
        
        # 预分配数组
        timestamps = np.zeros(num_records, dtype=np.uint64)
        ch0 = np.zeros(num_records, dtype=np.uint32)
        ch1 = np.zeros(num_records, dtype=np.uint32)
        ch2 = np.zeros(num_records, dtype=np.uint32)
        
        # 批量读取数据
        batch_size = 100000
        for i in range(0, num_records, batch_size):
            end_idx = min(i + batch_size, num_records)
            batch_count = end_idx - i
            
            # 读取批次数据 (每记录5个uint32)
            raw_data = np.frombuffer(
                f.read(batch_count * record_size), 
                dtype=np.uint32
            ).reshape(-1, 5)
            
            if len(raw_data) < batch_count:
                print("警告: 数据读取不完整")
                break
            
            # 重建64位时间戳
            timestamps[i:end_idx] = (
                raw_data[:, 0].astype(np.uint64) + 
                (raw_data[:, 1].astype(np.uint64) << 32)
            )
            
            ch0[i:end_idx] = raw_data[:, 2]
            ch1[i:end_idx] = raw_data[:, 3]
            ch2[i:end_idx] = raw_data[:, 4]
            
            if i % 500000 == 0:
                print(f"已读取: {{(end_idx/num_records)*100:.1f}}%")
    
    # 转换时间戳为相对时间(秒)
    time_sec = (timestamps - timestamps[0]).astype(np.float64) / 1e9
    
    # 构建返回字典
    data = {{
        "timestamps_ns": timestamps,
        "time_sec": time_sec,
        "ch0": ch0,
        "ch1": ch1,
        "ch2": ch2,
        "sample_rate": sample_rate,
        "num_samples": len(timestamps)
    }}
    
    print("✅ 数据加载完成!")
    print(f"📊 样本数: {{data['num_samples']}}")
    print(f"⏱️  时长: {{time_sec[-1]:.2f}} 秒")
    
    return data
"#, 
            bin_file,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            bin_file
        )
    }
    
    fn generate_python_script_part2(&self) -> String {
        r#"
def plot_preview(data, duration=1.0, start_time=0.0):
    """绘制数据预览"""
    
    # 计算时间范围
    mask = (data["time_sec"] >= start_time) & (data["time_sec"] <= start_time + duration)
    
    if not np.any(mask):
        print("警告: 在时间范围内没有数据")
        return
    
    time_subset = data["time_sec"][mask]
    ch0_subset = data["ch0"][mask]
    ch1_subset = data["ch1"][mask]
    ch2_subset = data["ch2"][mask]
    
    fig, axes = plt.subplots(3, 1, figsize=(12, 10))
    fig.suptitle("ADC数据预览")
    
    # 通道0
    axes[0].plot(time_subset, ch0_subset, "b-", linewidth=0.5)
    axes[0].set_title("通道 0")
    axes[0].set_ylabel("ADC值")
    axes[0].grid(True)
    
    # 通道1
    axes[1].plot(time_subset, ch1_subset, "r-", linewidth=0.5)
    axes[1].set_title("通道 1")
    axes[1].set_ylabel("ADC值")
    axes[1].grid(True)
    
    # 通道2
    axes[2].plot(time_subset, ch2_subset, "g-", linewidth=0.5)
    axes[2].set_title("通道 2")
    axes[2].set_xlabel("时间 (秒)")
    axes[2].set_ylabel("ADC值")
    axes[2].grid(True)
    
    plt.tight_layout()
    plt.show()
"#.to_string()
    }
    
    fn generate_python_script_part3(&self) -> String {
        r#"
def fft_analysis(data, channel="ch0", max_freq=None):
    """频谱分析"""
    signal = data[channel]
    sample_rate = data["sample_rate"]
    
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
    plt.title(channel.upper() + " 频谱分析")
    plt.xlabel("频率 (Hz)")
    plt.ylabel("幅度")
    plt.grid(True)
    plt.show()
    
    return positive_freqs, magnitude

if __name__ == "__main__":
    # 使用示例
    print("加载ADC数据...")
    data = load_adc_data()
    
    print("\\n绘制数据预览...")
    plot_preview(data)
    
    print("\\n进行频谱分析...")
    freqs, mag = fft_analysis(data, "ch0", max_freq=50000)  # 分析到50kHz
    
    print("\\n数据访问示例:")
    print("data[\"ch0\"]     - 通道0数据")
    print("data[\"time_sec\"] - 时间戳(秒)")
    print("plot_preview(data) - 绘制预览")
    print("fft_analysis(data, \"ch1\") - 频谱分析")
"#.to_string()
    }
}

impl CsvConverter {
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
    
    fn merge_channel_data(chunks: Vec<DataChunk>) -> Result<Vec<(usize, [u32; 3])>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        
        let max_samples = chunks.iter().map(|c| c.samples.len()).max().unwrap_or(0);
        let mut merged = Vec::with_capacity(max_samples);
        
        for sample_idx in 0..max_samples {
            let mut sample_data = [0u32; 3];
            
            for chunk in &chunks {
                if sample_idx < chunk.samples.len() {
                    sample_data[chunk.channel_id] = chunk.samples[sample_idx];
                }
            }
            
            merged.push((sample_idx, sample_data));
        }
        
        Ok(merged)
    }
    
    pub fn convert_matlab_binary(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 生成MATLAB兼容二进制文件: {}", output_file);
        
        let bin_file = format!("{}.bin", output_file.trim_end_matches(".bin"));
        let mut file = File::create(&bin_file)?;
        let mut writer = BufWriter::with_capacity(16 * 1024 * 1024, &mut file);
        
        // 写入文件头
        self.write_matlab_header(&mut writer, include_gps)?;
        
        // 计算基准时间戳
        let base_timestamp_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        
        // 使用优化的流式转换
        self.parallel_convert_matlab_binary(&mut writer, base_timestamp_ns, include_gps)?;
        
        // 生成MATLAB加载脚本
        let matlab_script = self.generate_matlab_script(&bin_file);
        let script_file = format!("{}_loader.m", output_file.trim_end_matches(".bin"));
        std::fs::write(&script_file, matlab_script)?;
        
        // 生成Python加载脚本
        let python_script = self.generate_python_script(&bin_file);
        let py_script_file = format!("{}_loader.py", output_file.trim_end_matches(".bin"));
        std::fs::write(&py_script_file, python_script)?;
        
        // 生成信息文件
        let info_content = self.generate_info_file(&bin_file, include_gps);
        let info_file = format!("{}_info.txt", output_file.trim_end_matches(".bin"));
        std::fs::write(&info_file, info_content)?;
        
        println!("✅ MATLAB二进制转换完成！");
        println!("📁 数据文件: {}", bin_file);
        println!("📜 MATLAB脚本: {}", script_file);
        println!("🐍 Python脚本: {}", py_script_file);
        println!("📋 信息文件: {}", info_file);
        
        Ok(())
    }
    
    fn write_matlab_header(&self, writer: &mut BufWriter<File>, include_gps: bool) -> Result<()> {
        // 魔数 "ADC_DATA" (8字节)
        writer.write_all(b"ADC_DATA")?;
        
        // 版本号 (4字节)
        writer.write_all(&1u32.to_le_bytes())?;
        
        // 采样率 (4字节)
        writer.write_all(&self.sample_rate.to_le_bytes())?;
        
        // 通道数 (4字节)
        writer.write_all(&3u32.to_le_bytes())?;
        
        // 基础时间戳 (8字节)
        let base_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        writer.write_all(&base_timestamp.to_le_bytes())?;
        
        // GPS标志 (4字节)
        writer.write_all(&(if include_gps { 1u32 } else { 0u32 }).to_le_bytes())?;
        
        Ok(())
    }
}
    axes[2].grid(True)
    
    plt.tight_layout()
    plt.show()
"#.to_string()
    }
    
    fn generate_python_script_part3(&self) -> String {
        r#"
def fft_analysis(data, channel="ch0", max_freq=None):
    """频谱分析"""
    signal = data[channel]
    sample_rate = data["sample_rate"]
    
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
    plt.title(channel.upper() + " 频谱分析")
    plt.xlabel("频率 (Hz)")
    plt.ylabel("幅度")
    plt.grid(True)
    plt.show()
    
    return positive_freqs, magnitude

if __name__ == "__main__":
    # 使用示例
    print("加载ADC数据...")
    data = load_adc_data()
    
    print("\\n绘制数据预览...")
    plot_preview(data)
    
    print("\\n进行频谱分析...")
    freqs, mag = fft_analysis(data, "ch0", max_freq=50000)  # 分析到50kHz
    
    print("\\n数据访问示例:")
    print("data[\"ch0\"]     - 通道0数据")
    print("data[\"time_sec\"] - 时间戳(秒)")
    print("plot_preview(data) - 绘制预览")
    print("fft_analysis(data, \"ch1\") - 频谱分析")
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
                // MAT v7.3格式大小估算
                let record_size = 20u64;
                let data_size = samples_per_channel * record_size;
                (data_size as f64 * 1.2) / 1024.0 / 1024.0 / 1024.0  // 考虑压缩和元数据
            }
        };
        
        Ok(size_gb)
    }
}
    axes[2].grid(True)
    
    plt.tight_layout()
    plt.show()
"#.to_string()
    }
    
    fn generate_python_script_part3(&self) -> String {
        r#"
def fft_analysis(data, channel="ch0", max_freq=None):
    """频谱分析"""
    signal = data[channel]
    sample_rate = data["sample_rate"]
    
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
    plt.title(channel.upper() + " 频谱分析")
    plt.xlabel("频率 (Hz)")
    plt.ylabel("幅度")
    plt.grid(True)
    plt.show()
    
    return positive_freqs, magnitude

if __name__ == "__main__":
    # 使用示例
    print("加载ADC数据...")
    data = load_adc_data()
    
    print("\\n绘制数据预览...")
    plot_preview(data)
    
    print("\\n进行频谱分析...")
    freqs, mag = fft_analysis(data, "ch0", max_freq=50000)  # 分析到50kHz
    
    print("\\n数据访问示例:")
    print("data[\"ch0\"]     - 通道0数据")
    print("data[\"time_sec\"] - 时间戳(秒)")
    print("plot_preview(data) - 绘制预览")
    print("fft_analysis(data, \"ch1\") - 频谱分析")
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
                // MAT v7.3格式大小估算
                let record_size = 20u64;
                let data_size = samples_per_channel * record_size;
                (data_size as f64 * 1.2) / 1024.0 / 1024.0 / 1024.0  // 考虑压缩和元数据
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

impl CsvConverter {
    fn generate_matlab_script(&self, bin_file: &str) -> String {
        format!(r#"function data = load_adc_data()
%% 加载AD7982 ADC数据
%% 文件: {}
%% 生成时间: {}

fprintf('正在加载ADC数据...\n');

% 打开二进制文件
fid = fopen('{}', 'rb');
if fid == -1
    error('无法打开文件: {}');
end

try
    % 读取文件头 (32字节)
    magic = fread(fid, 8, 'char=>char')';
    if ~strcmp(magic, 'ADC_DATA')
        error('文件格式错误: 魔数不匹配');
    end
    
    version = fread(fid, 1, 'uint32');
    sample_rate = fread(fid, 1, 'uint32');
    num_channels = fread(fid, 1, 'uint32');
    base_timestamp = fread(fid, 1, 'uint64');
    gps_flag = fread(fid, 1, 'uint32');
    
    fprintf('文件版本: %d\n', version);
    fprintf('采样率: %d Hz\n', sample_rate);
    fprintf('通道数: %d\n', num_channels);
    fprintf('GPS数据: %s\n', if gps_flag, 'Yes', 'No');
    
    % 计算数据记录数
    current_pos = ftell(fid);
    fseek(fid, 0, 'eof');
    file_size = ftell(fid);
    fseek(fid, current_pos, 'bof');
    
    record_size = 20; % 8字节时间戳 + 3*4字节ADC
    num_records = (file_size - current_pos) / record_size;
    
    fprintf('数据记录数: %d\n', num_records);
    
    % 预分配数组
    timestamps = zeros(num_records, 1, 'uint64');
    ch0 = zeros(num_records, 1, 'uint32');
    ch1 = zeros(num_records, 1, 'uint32');
    ch2 = zeros(num_records, 1, 'uint32');
    
    % 批量读取数据
    batch_size = 100000;
    for i = 1:batch_size:num_records
        end_idx = min(i + batch_size - 1, num_records);
        batch_count = end_idx - i + 1;
        
        % 读取批次数据
        raw_data = fread(fid, batch_count * 5, 'uint32');
        if length(raw_data) < batch_count * 5
            warning('数据读取不完整');
            break;
        end
        
        % 重新整形数据
        raw_data = reshape(raw_data, 5, batch_count)';
        
        % 分离时间戳和ADC数据
        timestamps(i:end_idx) = raw_data(:, 1) + raw_data(:, 2) * 2^32;
        ch0(i:end_idx) = raw_data(:, 3);
        ch1(i:end_idx) = raw_data(:, 4);
        ch2(i:end_idx) = raw_data(:, 5);
        
        if mod(i, 500000) == 1
            fprintf('已读取: %.1f%%\n', (end_idx/num_records)*100);
        end
    end
    
    fclose(fid);
    
    % 转换时间戳为相对时间(秒)
    time_sec = double(timestamps - timestamps(1)) / 1e9;
    
    % 构建返回结构
    data.timestamps_ns = timestamps;
    data.time_sec = time_sec;
    data.ch0 = ch0;
    data.ch1 = ch1;
    data.ch2 = ch2;
    data.sample_rate = sample_rate;
    data.num_samples = length(timestamps);
    
    fprintf('✅ 数据加载完成!\n');
    fprintf('📊 样本数: %d\n', data.num_samples);
    fprintf('⏱️  时长: %.2f 秒\n', time_sec(end));
    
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
%% title('Channel 0 ADC Data');
%% xlabel('Time (seconds)');
%% ylabel('ADC Value');
"#, 
            bin_file,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            bin_file,
            bin_file
        )
    }
    
    fn generate_python_script(&self, bin_file: &str) -> String {
        let part1 = self.generate_python_script_part1(bin_file);
        let part2 = self.generate_python_script_part2();
        let part3 = self.generate_python_script_part3();
        
        format!("{}{}{}", part1, part2, part3)
    }
    
    fn generate_python_script_part1(&self, bin_file: &str) -> String {
        format!(r#"#!/usr/bin/env python3
"""
AD7982 ADC数据加载器
文件: {}
生成时间: {}
"""

import numpy as np
import matplotlib.pyplot as plt
import struct
from pathlib import Path

def load_adc_data(filename="{}"):
    """加载AD7982 ADC二进制数据"""
    
    print(f"正在加载ADC数据: {{filename}}")
    
    with open(filename, "rb") as f:
        # 读取文件头 (32字节)
        magic = f.read(8).decode("ascii")
        if magic != "ADC_DATA":
            raise ValueError(f"文件格式错误: 魔数 '{{magic}}' != 'ADC_DATA'")
        
        version = struct.unpack("<I", f.read(4))[0]
        sample_rate = struct.unpack("<I", f.read(4))[0]
        num_channels = struct.unpack("<I", f.read(4))[0]
        base_timestamp = struct.unpack("<Q", f.read(8))[0]
        gps_flag = struct.unpack("<I", f.read(4))[0]
        
        print(f"文件版本: {{version}}")
        print(f"采样率: {{sample_rate}} Hz")
        print(f"通道数: {{num_channels}}")
        print(f"GPS数据: {{'Yes' if gps_flag else 'No'}}")
        
        # 计算数据记录数
        current_pos = f.tell()
        f.seek(0, 2)  # 移到文件末尾
        file_size = f.tell()
        f.seek(current_pos)  # 回到数据开始位置
        
        record_size = 20  # 8字节时间戳 + 3*4字节ADC
        num_records = (file_size - current_pos) // record_size
        
        print(f"数据记录数: {{num_records}}")
        
        # 预分配数组
        timestamps = np.zeros(num_records, dtype=np.uint64)
        ch0 = np.zeros(num_records, dtype=np.uint32)
        ch1 = np.zeros(num_records, dtype=np.uint32)
        ch2 = np.zeros(num_records, dtype=np.uint32)
        
        # 批量读取数据
        batch_size = 100000
        for i in range(0, num_records, batch_size):
            end_idx = min(i + batch_size, num_records)
            batch_count = end_idx - i
            
            # 读取批次数据 (每记录5个uint32)
            raw_data = np.frombuffer(
                f.read(batch_count * record_size), 
                dtype=np.uint32
            ).reshape(-1, 5)
            
            if len(raw_data)
        let part2 = self.generate_python_script_part2();
        let part3 = self.generate_python_script_part3();
        
        format!("{}{}{}", part1, part2, part3)
    }
    
    fn generate_python_script_part1(&self, bin_file: &str) -> String {
        format!(r#"#!/usr/bin/env python3
"""
AD7982 ADC数据加载器
文件: {}
生成时间: {}
"""

import numpy as np
import matplotlib.pyplot as plt
import struct
from pathlib import Path

def load_adc_data(filename="{}"):
    """加载AD7982 ADC二进制数据
        if length(raw_data) < batch_count * 5
            warning('数据读取不完整');
            break;
        end
        
        % 重新整形数据
        raw_data = reshape(raw_data, 5, batch_count)';
        
        % 分离时间戳和ADC数据
        timestamps(i:end_idx) = raw_data(:, 1) + raw_data(:, 2) * 2^32;
        ch0(i:end_idx) = raw_data(:, 3);
        ch1(i:end_idx) = raw_data(:, 4);
        ch2(i:end_idx) = raw_data(:, 5);
        
        if mod(i, 500000) == 1
            fprintf('已读取: %.1f%%\n', (end_idx/num_records)*100);
        end
    end
    
    fclose(fid);
    
    % 转换时间戳为相对时间(秒)
    time_sec = double(timestamps - timestamps(1)) / 1e9;
    
    % 构建返回结构
    data.timestamps_ns = timestamps;
    data.time_sec = time_sec;
    data.ch0 = ch0;
    data.ch1 = ch1;
    data.ch2 = ch2;
    data.sample_rate = sample_rate;
    data.num_samples = length(timestamps);
    
    fprintf('✅ 数据加载完成!\n');
    fprintf('📊 样本数: %d\n', data.num_samples);
    fprintf('⏱️  时长: %.2f 秒\n', time_sec(end));
    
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
%% title('Channel 0 ADC Data');
%% xlabel('Time (seconds)');
%% ylabel('ADC Value');
"#, 
            bin_file,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            bin_file,
            bin_file
        )
    }
    
    fn generate_python_script(&self, bin_file: &str) -> String {
        let part1 = self.generate_python_script_part1(bin_file);
        let part2 = self.generate_python_script_part2();
        let part3 = self.generate_python_script_part3();
        
        format!("{}{}{}", part1, part2, part3)
    }
    
    fn generate_python_script_part1(&self, bin_file: &str) -> String {
        format!(r#"#!/usr/bin/env python3
"""
AD7982 ADC数据加载器
文件: {}
生成时间: {}
"""

import numpy as np
import matplotlib.pyplot as plt
import struct
from pathlib import Path

def load_adc_data(filename="{}"):
    """加载AD7982 ADC二进制数据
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

// 数据块结构
struct DataChunk {
    channel_id: usize,
    start_sample: u64,
    samples: Vec<u32>,
}

// SIMD优化的样本转换函数
fn convert_samples_simd(data:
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

// 数据块结构
struct DataChunk {
    channel_id: usize,
    start_sample: u64,
    samples: Vec<u32>,
}

// SIMD优化的样本转换函数
fn convert_samples_simd(data:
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
        offset += 8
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
        
        let latitude = f







