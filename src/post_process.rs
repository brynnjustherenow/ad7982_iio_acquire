use std::fs::File;
use std::io::{Read, BufReader};
use csv::Writer;
use anyhow::Result;

// GPS二进制文件读取器
struct GpsBinaryReader {
    reader: BufReader<File>,
}

impl GpsBinaryReader {
    fn new(filename: &str) -> Result<Self> {
        let file = File::open(filename)?;
        let reader = BufReader::new(file);
        Ok(Self { reader })
    }
    
    // 读取下一个GPS数据包
    fn read_next_packet(&mut self) -> Result<Option<GpsPacket>> {
        let mut buffer = [0u8; 71]; // 71字节固定大小
        
        match self.reader.read_exact(&mut buffer) {
            Ok(_) => {
                let packet = GpsPacket::from_bytes_with_sequence(&buffer);
                Ok(Some(packet))
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Ok(None) // 文件结束
            }
            Err(e) => Err(e.into()),
        }
    }
    
    // 读取所有GPS数据
    fn read_all_packets(&mut self) -> Result<Vec<GpsPacket>> {
        let mut packets = Vec::new();
        
        while let Some(packet) = self.read_next_packet()? {
            packets.push(packet);
        }
        
        Ok(packets)
    }
    
    // 按时间范围读取GPS数据
    fn read_time_range(&mut self, start_time: f64, end_time: f64) -> Result<Vec<GpsPacket>> {
        let mut packets = Vec::new();
        
        while let Some(packet) = self.read_next_packet()? {
            let timestamp = packet.data.timestamp;
            
            if timestamp >= start_time && timestamp <= end_time {
                packets.push(packet);
            } else if timestamp > end_time {
                break; // 假设数据按时间排序
            }
        }
        
        Ok(packets)
    }
}

// 后处理：二进制转CSV
struct BinaryToCSVConverter {
    input_files: [String; 3],
    output_file: String,
    sample_rate: u32,
    start_time: f64,
}

impl BinaryToCSVConverter {
    fn new(data_dir: &str, output_csv: &str) -> Self {
        Self {
            input_files: [
                format!("{}/ch0_1msps_data.bin", data_dir),
                format!("{}/ch1_1msps_data.bin", data_dir),
                format!("{}/ch2_1msps_data.bin", data_dir),
            ],
            output_file: output_csv.to_string(),
            sample_rate: 1_000_000,
            start_time: 0.0,
        }
    }
    
    fn convert_to_csv(&self) -> Result<()> {
        let mut readers: Vec<BufReader<File>> = Vec::new();
        
        // 打开三个通道文件
        for filename in &self.input_files {
            let file = File::open(filename)?;
            readers.push(BufReader::new(file));
        }
        
        // 创建CSV写入器
        let csv_file = File::create(&self.output_file)?;
        let mut csv_writer = Writer::from_writer(csv_file);
        
        // 写入CSV头部
        csv_writer.write_record(&[
            "timestamp", "sample_index", 
            "channel_0", "channel_1", "channel_2",
            "gps_lat", "gps_lon", "gps_alt"
        ])?;
        
        let mut sample_index = 0u64;
        let mut buffer = [0u8; 6]; // 3通道 × 2字节
        
        loop {
            let mut all_eof = true;
            let mut samples = [0u16; 3];
            
            // 从三个文件同步读取
            for (i, reader) in readers.iter_mut().enumerate() {
                match reader.read_exact(&mut buffer[0..2]) {
                    Ok(_) => {
                        samples[i] = u16::from_le_bytes([buffer[0], buffer[1]]);
                        all_eof = false;
                    }
                    Err(_) => samples[i] = 0, // EOF或错误
                }
            }
            
            if all_eof {
                break;
            }
            
            // 计算时间戳
            let timestamp = self.start_time + (sample_index as f64 / self.sample_rate as f64);
            
            // 写入CSV行（这里可以加入GPS数据）
            csv_writer.write_record(&[
                &timestamp.to_string(),
                &sample_index.to_string(),
                &samples[0].to_string(),
                &samples[1].to_string(),
                &samples[2].to_string(),
                "0.0", // GPS lat (需要从GPS文件读取)
                "0.0", // GPS lon
                "0.0", // GPS alt
            ])?;
            
            sample_index += 1;
            
            // 每100万行刷新一次
            if sample_index % 1_000_000 == 0 {
                csv_writer.flush()?;
                println!("已转换 {}M 样本", sample_index / 1_000_000);
            }
        }
        
        csv_writer.flush()?;
        println!("转换完成：{} 样本 -> {}", sample_index, self.output_file);
        
        Ok(())
    }
    
    fn convert_to_csv_with_gps(&self) -> Result<()> {
        // 打开ADC文件
        let mut adc_readers: Vec<BufReader<File>> = Vec::new();
        for filename in &self.input_files {
            let file = File::open(filename)?;
            adc_readers.push(BufReader::new(file));
        }
        
        // 打开GPS文件
        let mut gps_reader = GpsBinaryReader::new("gps_data.bin")?;
        let gps_packets = gps_reader.read_all_packets()?;
        let mut gps_index = 0;
        
        // 创建CSV写入器
        let csv_file = File::create(&self.output_file)?;
        let mut csv_writer = csv::Writer::from_writer(csv_file);
        
        // 写入CSV头部
        csv_writer.write_record(&[
            "timestamp", "sample_index", 
            "channel_0", "channel_1", "channel_2",
            "gps_lat", "gps_lon", "gps_alt", "gps_speed", "gps_heading",
            "gps_satellites", "gps_hdop", "gps_valid"
        ])?;
        
        let mut sample_index = 0u64;
        let mut buffer = [0u8; 6]; // 3通道 × 2字节
        
        loop {
            let mut all_eof = true;
            let mut samples = [0u16; 3];
            
            // 读取ADC数据
            for (i, reader) in adc_readers.iter_mut().enumerate() {
                match reader.read_exact(&mut buffer[0..2]) {
                    Ok(_) => {
                        samples[i] = u16::from_le_bytes([buffer[0], buffer[1]]);
                        all_eof = false;
                    }
                    Err(_) => samples[i] = 0,
                }
            }
            
            if all_eof {
                break;
            }
            
            // 计算当前时间戳
            let timestamp = self.start_time + (sample_index as f64 / self.sample_rate as f64);
            
            // 查找最接近的GPS数据
            let mut gps_data = None;
            while gps_index < gps_packets.len() {
                let gps_packet = &gps_packets[gps_index];
                let gps_time = gps_packet.data.timestamp;
                
                if (gps_time - timestamp).abs() < 0.5 { // 0.5秒容差
                    gps_data = Some(&gps_packet.data);
                    break;
                } else if gps_time > timestamp {
                    break;
                } else {
                    gps_index += 1;
                }
            }
            
            // 写入CSV行
            let (lat, lon, alt, speed, heading, satellites, hdop, valid) = 
                if let Some(gps) = gps_data {
                    (gps.latitude, gps.longitude, gps.altitude, gps.speed, 
                     gps.heading, gps.satellites, gps.hdop, gps.valid)
                } else {
                    (0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, false)
                };
            
            csv_writer.write_record(&[
                &timestamp.to_string(),
                &sample_index.to_string(),
                &samples[0].to_string(),
                &samples[1].to_string(),
                &samples[2].to_string(),
                &format!("{:.8}", lat),
                &format!("{:.8}", lon),
                &format!("{:.2}", alt),
                &format!("{:.2}", speed),
                &format!("{:.2}", heading),
                &satellites.to_string(),
                &format!("{:.2}", hdop),
                &(if valid { "1" } else { "0" }),
            ])?;
            
            sample_index += 1;
            
            if sample_index % 1_000_000 == 0 {
                csv_writer.flush()?;
                println!("已转换 {}M 样本", sample_index / 1_000_000);
            }
        }
        
        csv_writer.flush()?;
        println!("转换完成：{} 样本 -> {}", sample_index, self.output_file);
        
        Ok(())
    }
    
    // 分段转换（避免内存不足）
    fn convert_time_range(&self, start_sec: f64, duration_sec: f64) -> Result<()> {
        let start_sample = (start_sec * self.sample_rate as f64) as u64;
        let sample_count = (duration_sec * self.sample_rate as f64) as u64;
        
        // 只转换指定时间段
        // ... 实现细节
        
        Ok(())
    }
}

// 数据分析工具
struct DataAnalyzer {
    binary_files: [String; 3],
}

impl DataAnalyzer {
    fn calculate_statistics(&self) -> Result<ChannelStats> {
        // 直接从二进制文件计算统计信息
        // 比CSV快10倍以上
        Ok(ChannelStats::default())
    }
    
    fn export_filtered_data(&self, filter: &DataFilter) -> Result<()> {
        // 按条件导出数据子集
        Ok(())
    }
}

#[derive(Default)]
struct ChannelStats {
    mean: [f64; 3],
    std_dev: [f64; 3],
    min: [u16; 3],
    max: [u16; 3],
    sample_count: u64,
}

// 使用示例
fn main() -> Result<()> {
    let converter = BinaryToCSVConverter::new("./data", "output.csv");
    
    // 选择性转换
    match std::env::args().nth(1).as_deref() {
        Some("all") => converter.convert_to_csv()?,
        Some("range") => converter.convert_time_range(0.0, 60.0)?, // 只转换前60秒
        _ => {
            println!("用法: post_process [all|range]");
            println!("建议：先用range测试小段数据");
        }
    }
    
    Ok(())
}
