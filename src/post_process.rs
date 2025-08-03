use std::fs::File;
use std::io::{BufWriter, Write, SeekFrom, stdout, Read, Seek};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use anyhow::Result;
use memmap2::MmapOptions;
use csv;
use std::collections::HashMap;
use rayon::prelude::*;

const MEGA_BATCH_SIZE: usize = 1_000_000;

// GPS数据结构定义
#[derive(Debug, Clone)]
pub struct GpsData {
    pub timestamp_ns: u128,
    pub gps_time: f64,
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: f64,
    pub speed: f64,
    pub heading: f64,
    pub satellites: u8,
    pub hdop: f32,
    pub fix_quality: u8,
    pub valid: u8,
}

impl GpsData {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(71);
        bytes.extend_from_slice(&self.timestamp_ns.to_le_bytes());
        bytes.extend_from_slice(&self.gps_time.to_le_bytes());
        bytes.extend_from_slice(&self.latitude.to_le_bytes());
        bytes.extend_from_slice(&self.longitude.to_le_bytes());
        bytes.extend_from_slice(&self.altitude.to_le_bytes());
        bytes.extend_from_slice(&self.speed.to_le_bytes());
        bytes.extend_from_slice(&self.heading.to_le_bytes());
        bytes.push(self.satellites);
        bytes.extend_from_slice(&self.hdop.to_le_bytes());
        bytes.push(self.fix_quality);
        bytes.push(self.valid);
        bytes
    }
}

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

// 输出格式枚举
#[derive(Debug, Clone)]
pub enum OutputFormat {
    FullCsv,
    CompactCsv,
    MatlabBinary,
    Mat73,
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
        let base_timestamp_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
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
                let mut cache = GpsCache::new(&gps_file_path, 10000)?;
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
        
        for batch_start in (0..samples_per_file).step_by(batch_size) {
            let batch_end = std::cmp::min(batch_start + batch_size, samples_per_file);
            batch_records.clear();
            
            for sample_idx in batch_start..batch_end {
                let mut samples = [0u32; 3];
                
                // 读取所有通道的样本
                for (channel_id, mmap) in mmaps.iter().enumerate() {
                    let offset = sample_idx * self.bytes_per_sample;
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
                
                let timestamp_ns = base_timestamp_ns + (sample_idx as u128 * 1_000_000_000 / self.sample_rate as u128);
                
                let mut record = vec![timestamp_ns.to_string(), sample_idx.to_string()];
                record.extend(samples.iter().map(|&s| s.to_string()));
                
                // 添加GPS数据（如果需要）
                if let Some(ref mut gps_cache) = gps_cache {
                    if let Some(gps_data) = gps_cache.get_gps_for_timestamp(timestamp_ns)? {
                        record.extend(vec![
                            gps_data.latitude.to_string(),
                            gps_data.longitude.to_string(),
                            gps_data.altitude.to_string(),
                            gps_data.speed.to_string(),
                        ]);
                    } else {
                        record.extend(vec!["".to_string(); 4]);
                    }
                }
                
                batch_records.push(record);
            }
            
            // 写入批次记录
            for record in &batch_records {
                csv_writer.write_record(record)?;
            }
            
            total_samples += (batch_end - batch_start) as u64;
            
            // 进度显示
            if total_samples % 100_000 == 0 {
                let elapsed = start_time.elapsed();
                let rate = total_samples as f64 / elapsed.as_secs_f64();
                print!("\r🔄 已处理: {}K样本 | 速度: {:.0}K样本/秒", 
                       total_samples / 1000, rate / 1000.0);
                stdout().flush().unwrap();
            }
        }
        
        csv_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 流式转换完成！");
        println!("📊 总样本数: {}", total_samples);
        println!("⏱️  总耗时: {:.2} 秒", total_time.as_secs_f64());
        println!("🚀 平均速度: {:.0}K样本/秒", total_samples as f64 / total_time.as_secs_f64() / 1000.0);
        
        Ok(())
    }

    pub fn convert_matlab_binary(&self, output_file: &str, include_gps: bool) -> Result<()> {
        let bin_file = format!("{}.bin", output_file.trim_end_matches(".bin"));
        let file = File::create(&bin_file)?;
        let mut writer = BufWriter::new(file);
        
        // 写入文件头
        let base_timestamp_ns = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        
        writer.write_all(b"ADC_DATA")?; // 魔数 (8字节)
        writer.write_all(&1u32.to_le_bytes())?; // 版本 (4字节)
        writer.write_all(&(self.sample_rate as u32).to_le_bytes())?; // 采样率 (4字节)
        writer.write_all(&3u32.to_le_bytes())?; // 通道数 (4字节)
        writer.write_all(&(base_timestamp_ns as u64).to_le_bytes())?; // 基础时间戳 (8字节)
        writer.write_all(&(if include_gps { 1u32 } else { 0u32 }).to_le_bytes())?; // GPS标志 (4字节)
        
        // 使用优化的流式转换
        self.parallel_convert_matlab_binary(&mut writer, base_timestamp_ns, include_gps)?;
        
        // 生成信息文件
        let info_content = self.generate_info_file(&bin_file, include_gps);
        let info_file = format!("{}_info.txt", output_file.trim_end_matches(".bin"));
        std::fs::write(&info_file, info_content)?;
        
        println!("✅ MATLAB二进制转换完成！");
        println!("📁 数据文件: {}", bin_file);
        println!("📋 信息文件: {}", info_file);
        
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
        let mut mmaps = Vec::new();
        for channel_id in 0..3 {
            let file_path = format!("{}/ch{}_1msps_data.bin", self.data_dir, channel_id);
            let file = File::open(&file_path)?;
            let mmap = unsafe { MmapOptions::new().map(&file)? };
            mmaps.push(mmap);
        }
        
        // 计算最小文件大小
        let min_file_size = mmaps.iter()
            .map(|mmap| mmap.len())
            .min()
            .unwrap_or(0);
        
        let samples_per_file = min_file_size / self.bytes_per_sample;
        
        // 批量处理
        let batch_size = 50_000;
        
        for batch_start in (0..samples_per_file).step_by(batch_size) {
            let batch_end = std::cmp::min(batch_start + batch_size, samples_per_file);
            
            for sample_idx in batch_start..batch_end {
                let mut samples = [0u32; 3];
                
                // 读取所有通道的样本
                for (channel_id, mmap) in mmaps.iter().enumerate() {
                    let offset = sample_idx * self.bytes_per_sample;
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
                
                let timestamp_ns = base_timestamp_ns + (sample_idx as u128 * 1_000_000_000 / self.sample_rate as u128);
                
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
        }
        
        writer.flush()?;
        println!("\n✅ 二进制转换完成: {} 样本", total_samples);
        Ok(())
    }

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

数据记录 (每记录20字节):
  - 时间戳: 8字节 (uint64, 纳秒)
  - 通道0: 4字节 (uint32, ADC值)
  - 通道1: 4字节 (uint32, ADC值)
  - 通道2: 4字节 (uint32, ADC值)

数据特征:
---------
- 采样率: {:.2} MSPS (每通道)
- 总采样率: {:.2} MSPS
- 数据精度: 18位 (AD7982)
- 时间戳精度: 纳秒级
- 文件大小: 约 {:.1}MB/分钟

使用方法:
---------
MATLAB:
  >> data = load_adc_data('{}');
  >> plot(data.time_sec, double(data.ch0));

Python:
  >>> from python_loader import load_adc_data, plot_preview
  >>> data = load_adc_data('{}')
  >>> plot_preview(data)

注意事项:
---------
1. 时间戳为绝对时间(纳秒), 可转换为相对时间
2. ADC值为原始数字量, 需要根据参考电压转换为实际电压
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
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0),
            if include_gps { "是" } else { "否" },
            self.sample_rate as f64 / 1_000_000.0,
            (self.sample_rate * 3) as f64 / 1_000_000.0,
            (self.sample_rate * 3 * 20) as f64 / 1_000_000.0 * 60.0 / 1_000_000.0,
            bin_file,
            bin_file,
            env!("CARGO_PKG_VERSION")
        )
    }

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

// 主函数 - 用于独立运行后处理
fn main() -> Result<()> {
    println!("AD7982 数据后处理工具");
    
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        println!("使用方法: {} <数据目录> <输出文件> [--include-gps]", args[0]);
        return Ok(());
    }
    
    let data_dir = &args[1];
    let output_file = &args[2];
    let include_gps = args.len() > 3 && args[3] == "--include-gps";
    
    let converter = CsvConverter::new(data_dir.to_string(), 1_000_000, 3);
    
    if output_file.ends_with(".csv") {
        converter.convert_to_csv(output_file, include_gps)?;
    } else if output_file.ends_with(".bin") {
        converter.convert_matlab_binary(output_file, include_gps)?;
    } else {
        println!("不支持的输出格式，请使用 .csv 或 .bin 扩展名");
    }
    
    Ok(())
}

