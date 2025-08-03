use std::fs::{File, read_dir};
use std::io::{Read, BufReader, Write, stdout, BufWriter, Seek, SeekFrom};
use std::path::Path;
use csv::Writer;
use anyhow::Result;
use std::env;
use std::process::Command;

// 终端交互工具
struct TerminalUI;

impl TerminalUI {
    fn clear_screen() {
        print!("\x1B[2J\x1B[1;1H");
        stdout().flush().unwrap();
    }
    
    fn print_header() {
        println!("╔══════════════════════════════════════════════════════════════╗");
        println!("║                AD7982 数据转换工具 (CSV导出)                  ║");
        println!("║                     Linux Terminal版本                       ║");
        println!("╚══════════════════════════════════════════════════════════════╝");
        println!();
    }
    
    fn read_input(prompt: &str) -> String {
        print!("{}", prompt);
        stdout().flush().unwrap();
        
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        input.trim().to_string()
    }
    
    fn select_from_list<T: std::fmt::Display>(items: &[T], title: &str) -> Option<usize> {
        if items.is_empty() {
            println!("❌ 没有找到任何{}", title);
            return None;
        }
        
        println!("📋 可用的{}:", title);
        println!("┌────┬─────────────────────────────────────────────────────────┐");
        println!("│ 序号 │ {}                                                    │", title);
        println!("├────┼─────────────────────────────────────────────────────────┤");
        
        for (i, item) in items.iter().enumerate() {
            println!("│ {:2}   │ {:<55} │", i + 1, item);
        }
        
        println!("└────┴─────────────────────────────────────────────────────────┘");
        println!();
        
        loop {
            let input = Self::read_input(&format!("请选择 {} (1-{}, 0=退出): ", title, items.len()));
            
            if input == "0" {
                return None;
            }
            
            if let Ok(choice) = input.parse::<usize>() {
                if choice >= 1 && choice <= items.len() {
                    return Some(choice - 1);
                }
            }
            
            println!("❌ 无效选择，请输入 1-{} 或 0 退出", items.len());
        }
    }
    
    fn confirm(message: &str) -> bool {
        loop {
            let input = Self::read_input(&format!("{} (y/n): ", message));
            match input.to_lowercase().as_str() {
                "y" | "yes" | "是" => return true,
                "n" | "no" | "否" => return false,
                _ => println!("请输入 y/n"),
            }
        }
    }
    
    fn show_progress_bar(current: u64, total: u64, width: usize) {
        let percentage = if total > 0 { (current * 100) / total } else { 0 };
        let filled = if total > 0 { (current * width as u64) / total } else { 0 };
        
        print!("\r[");
        for i in 0..width {
            if i < filled as usize {
                print!("█");
            } else {
                print!("░");
            }
        }
        print!("] {}% ({}/{})", percentage, current, total);
        stdout().flush().unwrap();
    }
}

// 数据目录信息
#[derive(Debug, Clone)]
struct DataDirectory {
    path: String,
    name: String,
    timestamp: u128,
    size_mb: u64,
    channels: Vec<String>,
    has_gps: bool,
    metadata: Option<serde_json::Value>,
    estimated_csv_size_mb: u64,
}

impl std::fmt::Display for DataDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let datetime = chrono::DateTime::from_timestamp_nanos(self.timestamp as i64)
            .unwrap_or_else(|| chrono::Utc::now())
            .format("%Y-%m-%d %H:%M:%S");
        
        write!(f, "{} | {}MB→{}MB | {} 通道 | GPS:{}", 
               datetime, self.size_mb, self.estimated_csv_size_mb, 
               self.channels.len(), if self.has_gps { "✓" } else { "✗" })
    }
}

// USB设备信息
#[derive(Debug, Clone)]
struct UsbDevice {
    device: String,
    mount_point: Option<String>,
    label: String,
    size_gb: f64,
    available_gb: f64,
    filesystem: String,
    is_local: bool,  // 新增字段
}

impl std::fmt::Display for UsbDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_local {
            write!(f, "📁 当前目录 | {:.1}GB可用 | 本地存储", 
                   self.available_gb)
        } else {
            let status = if self.mount_point.is_some() { "已挂载" } else { "未挂载" };
            write!(f, "{} | {} | {:.1}GB可用/{:.1}GB总计 | {} | {}", 
                   self.device, self.label, self.available_gb, self.size_gb, 
                   self.filesystem, status)
        }
    }
}

// 数据目录扫描器
struct DataScanner;

impl DataScanner {
    fn scan_data_directories(base_paths: &[&str]) -> Result<Vec<DataDirectory>> {
        let mut directories = Vec::new();
        
        for base_path in base_paths {
            if !Path::new(base_path).exists() {
                continue;
            }
            
            for entry in read_dir(base_path)? {
                let entry = entry?;
                let path = entry.path();
                
                if path.is_dir() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.starts_with("data_") {
                            if let Ok(dir_info) = Self::analyze_directory(&path.to_string_lossy()) {
                                directories.push(dir_info);
                            }
                        }
                    }
                }
            }
        }
        
        // 按时间戳排序（最新的在前）
        directories.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        
        Ok(directories)
    }
    
    fn analyze_directory(path: &str) -> Result<DataDirectory> {
        let name = Path::new(path).file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        
        // 从目录名提取时间戳
        let timestamp = if let Some(ts_str) = name.strip_prefix("data_") {
            ts_str.parse::<u128>().unwrap_or(0)
        } else {
            0
        };
        
        let mut channels = Vec::new();
        let mut total_size = 0u64;
        let mut has_gps = false;
        let mut metadata = None;
        
        // 扫描目录内容
        if let Ok(entries) = read_dir(path) {
            for entry in entries {
                if let Ok(entry) = entry {
                    let file_path = entry.path();
                    let file_name = file_path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    
                    if file_name.starts_with("ch") && file_name.ends_with("_1msps_data.bin") {
                        channels.push(file_name.to_string());
                        if let Ok(meta) = entry.metadata() {
                            total_size += meta.len();
                        }
                    } else if file_name == "gps_data.bin" {
                        has_gps = true;
                    } else if file_name == "metadata.json" {
                        if let Ok(content) = std::fs::read_to_string(&file_path) {
                            metadata = serde_json::from_str(&content).ok();
                        }
                    }
                }
            }
        }
        
        channels.sort();
        
        // 估算CSV文件大小 (通常比二进制大3-4倍)
        let estimated_csv_size_mb = (total_size * 4) / 1024 / 1024;
        
        Ok(DataDirectory {
            path: path.to_string(),
            name,
            timestamp,
            size_mb: total_size / 1024 / 1024,
            channels,
            has_gps,
            metadata,
            estimated_csv_size_mb,
        })
    }
}

// USB设备扫描器
struct UsbScanner;

impl UsbScanner {
    fn scan_usb_devices() -> Result<Vec<UsbDevice>> {
        let mut devices = Vec::new();
        
        // 添加当前目录选项
        if let Ok(current_dir_device) = Self::create_current_directory_option() {
            devices.push(current_dir_device);
        }
        
        // 使用lsblk获取块设备信息
        let output = Command::new("lsblk")
            .args(&["-J", "-o", "NAME,SIZE,FSTYPE,LABEL,MOUNTPOINT,TYPE"])
            .output()?;
        
        if !output.status.success() {
            return Err(anyhow::anyhow!("lsblk命令执行失败"));
        }
        
        let output_str = String::from_utf8_lossy(&output.stdout);
        let json: serde_json::Value = serde_json::from_str(&output_str)?;
        
        if let Some(blockdevices) = json["blockdevices"].as_array() {
            for device in blockdevices {
                if let Some(device_type) = device["type"].as_str() {
                    if device_type == "disk" {
                        if let Some(children) = device["children"].as_array() {
                            for partition in children {
                                if let Some(usb_device) = Self::parse_partition(partition)? {
                                    if Self::is_removable_device(&usb_device.device)? {
                                        devices.push(usb_device);
                                    }
                                }
                            }
                        } else {
                            if let Some(usb_device) = Self::parse_partition(device)? {
                                if Self::is_removable_device(&usb_device.device)? {
                                    devices.push(usb_device);
                                }
                            }
                        }
                    }
                }
            }
        }
        
        Ok(devices)
    }
    
    fn create_current_directory_option() -> Result<UsbDevice> {
        let current_dir = std::env::current_dir()?;
        let current_dir_str = current_dir.to_string_lossy().to_string();
        let available_gb = Self::get_available_space(&current_dir_str).unwrap_or(0.0);
        
        Ok(UsbDevice {
            device: "current_directory".to_string(),
            mount_point: Some(current_dir_str),
            label: "当前目录".to_string(),
            size_gb: available_gb,
            available_gb,
            filesystem: "local".to_string(),
            is_local: true,
        })
    }
    
    fn parse_partition(partition: &serde_json::Value) -> Result<Option<UsbDevice>> {
        let name = partition["name"].as_str().unwrap_or("").to_string();
        let device = format!("/dev/{}", name);
        
        let size_str = partition["size"].as_str().unwrap_or("0");
        let size_gb = Self::parse_size_to_gb(size_str);
        
        let filesystem = partition["fstype"].as_str().unwrap_or("unknown").to_string();
        let label = partition["label"].as_str().unwrap_or(&name).to_string();
        let mount_point = partition["mountpoint"].as_str().map(|s| s.to_string());
        
        let available_gb = if let Some(ref mount) = mount_point {
            Self::get_available_space(mount).unwrap_or(0.0)
        } else {
            size_gb
        };
        
        if size_gb > 0.0 && !filesystem.is_empty() && filesystem != "unknown" {
            Ok(Some(UsbDevice {
                device,
                mount_point,
                label,
                size_gb,
                available_gb,
                filesystem,
                is_local:false
            }))
        } else {
            Ok(None)
        }
    }
    
    fn parse_size_to_gb(size_str: &str) -> f64 {
        let size_str = size_str.trim();
        if size_str.is_empty() {
            return 0.0;
        }
        
        let (number_part, unit) = if size_str.ends_with('G') {
            (&size_str[..size_str.len()-1], "G")
        } else if size_str.ends_with('M') {
            (&size_str[..size_str.len()-1], "M")
        } else if size_str.ends_with('K') {
            (&size_str[..size_str.len()-1], "K")
        } else {
            (size_str, "B")
        };
        
        if let Ok(number) = number_part.parse::<f64>() {
            match unit {
                "G" => number,
                "M" => number / 1024.0,
                "K" => number / (1024.0 * 1024.0),
                _ => number / (1024.0 * 1024.0 * 1024.0),
            }
        } else {
            0.0
        }
    }
    
    fn get_available_space(mount_point: &str) -> Result<f64> {
        let output = Command::new("df")
            .args(&["-BG", mount_point])
            .output()?;
        
        if output.status.success() {
            let output_str = String::from_utf8_lossy(&output.stdout);
            let lines: Vec<&str> = output_str.lines().collect();
            
            if lines.len() >= 2 {
                let fields: Vec<&str> = lines[1].split_whitespace().collect();
                if fields.len() >= 4 {
                    let available_str = fields[3].trim_end_matches('G');
                    return Ok(available_str.parse::<f64>().unwrap_or(0.0));
                }
            }
        }
        
        Ok(0.0)
    }
    
    fn is_removable_device(device: &str) -> Result<bool> {
        let device_name = device.trim_start_matches("/dev/");
        let base_device = device_name.trim_end_matches(char::is_numeric);
        
        let removable_path = format!("/sys/block/{}/removable", base_device);
        
        if let Ok(content) = std::fs::read_to_string(&removable_path) {
            Ok(content.trim() == "1")
        } else {
            Ok(device_name.starts_with("sd") && device_name != "sda")
        }
    }
    
    fn mount_device(device: &str) -> Result<String> {
        let mount_point = format!("/tmp/usb_mount_{}", 
                                 device.replace("/dev/", "").replace("/", "_"));
        
        std::fs::create_dir_all(&mount_point)?;
        
        let output = Command::new("sudo")
            .args(&["mount", device, &mount_point])
            .output()?;
        
        if output.status.success() {
            Ok(mount_point)
        } else {
            let error = String::from_utf8_lossy(&output.stderr);
            Err(anyhow::anyhow!("挂载失败: {}", error))
        }
    }
    
    fn unmount_device(mount_point: &str) -> Result<()> {
        let output = Command::new("sudo")
            .args(&["umount", mount_point])
            .output()?;
        
        if output.status.success() {
            let _ = std::fs::remove_dir(mount_point);
            Ok(())
        } else {
            let error = String::from_utf8_lossy(&output.stderr);
            Err(anyhow::anyhow!("卸载失败: {}", error))
        }
    }
}

// 内存优化配置
const READ_BUFFER_SIZE: usize = 1024 * 1024;      // 1MB读取缓冲区
const WRITE_BUFFER_SIZE: usize = 4 * 1024 * 1024; // 4MB写入缓冲区
const CSV_FLUSH_INTERVAL: usize = 10_000;         // 每10K行刷新一次
const PROGRESS_UPDATE_INTERVAL: usize = 100_000;  // 每100K样本更新进度

// 流式CSV转换器 - 避免内存溢出
struct StreamingCsvConverter {
    data_dir: String,
    sample_rate: u32,
    bytes_per_sample: usize,
    total_samples: u64,
}

impl StreamingCsvConverter {
    fn new(data_dir: &str) -> Result<Self> {
        let bytes_per_sample = Self::detect_data_format(data_dir)?;
        let total_samples = Self::estimate_total_samples(data_dir, bytes_per_sample)?;
        
        Ok(Self {
            data_dir: data_dir.to_string(),
            sample_rate: 1_000_000,
            bytes_per_sample,
            total_samples,
        })
    }
    
    fn detect_data_format(data_dir: &str) -> Result<usize> {
        let ch0_file = format!("{}/ch0_1msps_data.bin", data_dir);
        
        if !Path::new(&ch0_file).exists() {
            return Err(anyhow::anyhow!("找不到通道0数据文件"));
        }
        
        let file = File::open(&ch0_file)?;
        let file_size = file.metadata()?.len();
        
        // 检测实际数据结束位置
        let actual_data_size = Self::detect_actual_data_size(&ch0_file, file_size)?;
        
        println!("📏 文件总大小: {:.2}GB, 实际数据: {:.2}GB", 
                 file_size as f64 / 1024.0 / 1024.0 / 1024.0,
                 actual_data_size as f64 / 1024.0 / 1024.0 / 1024.0);
        
        // 基于实际数据大小判断格式
        let estimated_samples_16bit = actual_data_size / 2;
        let estimated_samples_24bit = actual_data_size / 3;
        
        let expected_samples_per_hour = 3_600_000_000u64;
        
        if estimated_samples_24bit > expected_samples_per_hour / 10 {
            println!("📊 检测到24位数据格式 (3字节/样本)");
            Ok(3)
        } else {
            println!("📊 检测到16位数据格式 (2字节/样本)");
            Ok(2)
        }
    }
    
    // 检测实际数据结束位置，避免读取mmap扩容产生的空数据
    fn detect_actual_data_size(file_path: &str, file_size: u64) -> Result<u64> {
        let mut file = File::open(file_path)?;
        
        // 从文件末尾开始向前搜索，寻找非零数据
        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB块
        let mut buffer = vec![0u8; CHUNK_SIZE];
        let mut actual_size = file_size;
        
        // 如果文件很小，直接返回
        if file_size < CHUNK_SIZE as u64 {
            return Ok(file_size);
        }
        
        // 从末尾开始检查
        let mut pos = file_size;
        let mut consecutive_zero_chunks = 0;
        
        while pos > 0 && consecutive_zero_chunks < 10 { // 最多检查10个连续的零块
            let chunk_start = if pos >= CHUNK_SIZE as u64 {
                pos - CHUNK_SIZE as u64
            } else {
                0
            };
            
            let chunk_size = (pos - chunk_start) as usize;
            file.seek(SeekFrom::Start(chunk_start))?;
            file.read_exact(&mut buffer[..chunk_size])?;
            
            // 检查这个块是否全为零
            let is_all_zero = buffer[..chunk_size].iter().all(|&b| b == 0);
            
            if is_all_zero {
                consecutive_zero_chunks += 1;
                actual_size = chunk_start;
                pos = chunk_start;
            } else {
                // 找到非零数据，在这个块内精确定位
                for i in (0..chunk_size).rev() {
                    if buffer[i] != 0 {
                        actual_size = chunk_start + i as u64 + 1;
                        return Ok(actual_size);
                    }
                }
                break;
            }
        }
        
        // 如果检测到大量零数据，警告用户
        if consecutive_zero_chunks >= 5 {
            let zero_size = file_size - actual_size;
            println!("⚠️  检测到 {:.2}MB 尾部空数据 (可能由于非正常退出)", 
                     zero_size as f64 / 1024.0 / 1024.0);
        }
        
        Ok(actual_size)
    }
    
    fn estimate_total_samples(data_dir: &str, bytes_per_sample: usize) -> Result<u64> {
        let ch0_file = format!("{}/ch0_1msps_data.bin", data_dir);
        let file = File::open(&ch0_file)?;
        let file_size = file.metadata()?.len();
        
        // 使用实际数据大小而不是文件大小
        let actual_data_size = Self::detect_actual_data_size(&ch0_file, file_size)?;
        Ok(actual_data_size / bytes_per_sample as u64)
    }
    
    fn convert_to_csv_streaming(&self, output_file: &str, include_gps: bool) -> Result<()> {
        println!("🚀 开始流式转换 (预估{}M样本)...", self.total_samples / 1_000_000);
        
        // 计算每个文件的实际数据大小
        let adc_files = [
            format!("{}/ch0_1msps_data.bin", self.data_dir),
            format!("{}/ch1_1msps_data.bin", self.data_dir),
            format!("{}/ch2_1msps_data.bin", self.data_dir),
        ];
        
        let mut adc_readers: Vec<BufReader<File>> = Vec::new();
        let mut actual_data_sizes: Vec<u64> = Vec::new();
        
        for filename in &adc_files {
            if !Path::new(filename).exists() {
                return Err(anyhow::anyhow!("找不到文件: {}", filename));
            }
            
            let file = File::open(filename)?;
            let file_size = file.metadata()?.len();
            let actual_size = Self::detect_actual_data_size(filename, file_size)?;
            actual_data_sizes.push(actual_size);
            
            let reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
            adc_readers.push(reader);
        }
        
        // 使用最小的实际数据大小来确定样本数
        let min_actual_size = *actual_data_sizes.iter().min().unwrap();
        let actual_total_samples = min_actual_size / self.bytes_per_sample as u64;
        
        println!("📊 实际可处理样本数: {}M", actual_total_samples / 1_000_000);
        
        // 流式加载GPS数据
        let mut gps_reader = if include_gps {
            let gps_file = format!("{}/gps_data.bin", self.data_dir);
            if Path::new(&gps_file).exists() {
                println!("📍 准备GPS数据流...");
                Some(GpsStreamReader::new(&gps_file)?)
            } else {
                println!("⚠️  GPS文件不存在");
                None
            }
        } else {
            None
        };
        
        // 创建带缓冲的CSV写入器
        let csv_file = File::create(output_file)?;
        let buffered_writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, csv_file);
        let mut csv_writer = csv::Writer::from_writer(buffered_writer);
        
        // 写入CSV头部
        if include_gps {
            csv_writer.write_record(&[
                "timestamp", "sample_index", 
                "channel_0", "channel_1", "channel_2",
                "gps_lat", "gps_lon", "gps_alt", "gps_speed", "gps_heading",
                "gps_satellites", "gps_hdop", "gps_valid"
            ])?;
        } else {
            csv_writer.write_record(&[
                "timestamp", "sample_index", 
                "channel_0", "channel_1", "channel_2"
            ])?;
        }
        
        let mut sample_index = 0u64;
        let mut buffer = vec![0u8; self.bytes_per_sample];
        let mut csv_row_count = 0usize;
        let mut bytes_read_per_channel = vec![0u64; 3];
        
        println!("🔄 开始流式转换数据...");
        let start_time = std::time::Instant::now();
        
        loop {
            let mut all_eof = true;
            let mut samples = [0u32; 3];
            
            // 逐样本读取ADC数据，检查是否超出实际数据范围
            for (i, reader) in adc_readers.iter_mut().enumerate() {
                if bytes_read_per_channel[i] + self.bytes_per_sample as u64 <= actual_data_sizes[i] {
                    match reader.read_exact(&mut buffer) {
                        Ok(_) => {
                            // 额外检查：如果读取的数据全为零且接近文件末尾，可能是空数据
                            let is_likely_padding = bytes_read_per_channel[i] > actual_data_sizes[i] * 9 / 10 
                                && buffer.iter().all(|&b| b == 0);
                            
                            if !is_likely_padding {
                                samples[i] = if self.bytes_per_sample == 3 {
                                    (buffer[0] as u32) | 
                                    ((buffer[1] as u32) << 8) | 
                                    ((buffer[2] as u32) << 16)
                                } else {
                                    u16::from_le_bytes([buffer[0], buffer[1]]) as u32
                                };
                                bytes_read_per_channel[i] += self.bytes_per_sample as u64;
                                all_eof = false;
                            } else {
                                samples[i] = 0;
                                println!("\n⚠️  通道{}检测到尾部空数据，停止读取", i);
                            }
                        }
                        Err(_) => samples[i] = 0,
                    }
                } else {
                    samples[i] = 0;
                }
            }
            
            if all_eof || sample_index >= actual_total_samples {
                break;
            }
            
            let timestamp = sample_index as f64 / self.sample_rate as f64;
            
            if include_gps {
                // 流式获取GPS数据
                let gps_data = if let Some(ref mut gps_reader) = gps_reader {
                    gps_reader.get_gps_for_timestamp(timestamp)?
                } else {
                    None
                };
                
                let (lat, lon, alt, speed, heading, satellites, hdop, valid) = 
                    if let Some(gps) = gps_data {
                        (gps.latitude, gps.longitude, gps.altitude, gps.speed, 
                         gps.heading, gps.satellites, gps.hdop, gps.valid)
                    } else {
                        (0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, 0)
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
                    &valid.to_string(),
                ])?;
            } else {
                csv_writer.write_record(&[
                    &timestamp.to_string(),
                    &sample_index.to_string(),
                    &samples[0].to_string(),
                    &samples[1].to_string(),
                    &samples[2].to_string(),
                ])?;
            }
            
            sample_index += 1;
            csv_row_count += 1;
            
            // 定期刷新CSV缓冲区
            if csv_row_count % CSV_FLUSH_INTERVAL == 0 {
                csv_writer.flush()?;
            }
            
            // 显示进度和内存使用情况
            if sample_index % PROGRESS_UPDATE_INTERVAL as u64 == 0 {
                let progress = (sample_index * 100) / actual_total_samples;
                let elapsed = start_time.elapsed();
                let rate = sample_index as f64 / elapsed.as_secs_f64();
                let eta_seconds = if rate > 0.0 {
                    (actual_total_samples - sample_index) as f64 / rate
                } else {
                    0.0
                };
                
                print!("\r🔄 进度: {}% ({}/{}M) | 速度: {:.0}K样本/秒 | 预计剩余: {:.0}分钟", 
                       progress, 
                       sample_index / 1_000_000, 
                       actual_total_samples / 1_000_000,
                       rate / 1000.0,
                       eta_seconds / 60.0);
                stdout().flush().unwrap();
                
                // 检查内存使用情况
                if sample_index % (PROGRESS_UPDATE_INTERVAL as u64 * 10) == 0 {
                    Self::check_memory_usage();
                }
            }
        }
        
        // 最终刷新
        csv_writer.flush()?;
        
        let total_time = start_time.elapsed();
        println!("\n✅ 转换完成：{} 样本，耗时 {:.1} 分钟", 
                 sample_index, total_time.as_secs_f64() / 60.0);
        
        Ok(())
    }
    
    fn check_memory_usage() {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if line.starts_with("VmRSS:") {
                    if let Some(memory_str) = line.split_whitespace().nth(1) {
                        if let Ok(memory_kb) = memory_str.parse::<u64>() {
                            let memory_mb = memory_kb / 1024;
                            if memory_mb > 500 {
                                println!("\n⚠️  内存使用: {}MB", memory_mb);
                            }
                        }
                    }
                    break;
                }
            }
        }
    }
}

// GPS流式读取器 - 避免一次性加载所有GPS数据
struct GpsStreamReader {
    reader: BufReader<File>,
    current_gps: Option<GpsData>,
    next_gps: Option<GpsData>,
    buffer: [u8; 71],
}

impl GpsStreamReader {
    fn new(gps_file: &str) -> Result<Self> {
        let file = File::open(gps_file)?;
        let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
        let buffer = [0u8; 71];
        
        let mut stream_reader = Self {
            reader,
            current_gps: None,
            next_gps: None,
            buffer,
        };
        
        // 预读第一个GPS数据
        stream_reader.advance_gps()?;
        
        Ok(stream_reader)
    }
    
    fn advance_gps(&mut self) -> Result<()> {
        self.current_gps = self.next_gps.take();
        
        match self.reader.read_exact(&mut self.buffer) {
            Ok(_) => {
                if let Ok(gps) = Self::parse_gps_packet(&self.buffer) {
                    self.next_gps = Some(gps);
                }
            }
            Err(_) => {
                self.next_gps = None;
            }
        }
        
        Ok(())
    }
    
    fn get_gps_for_timestamp(&mut self, timestamp: f64) -> Result<Option<GpsData>> {
        // 寻找最接近的GPS数据
        while let Some(ref next_gps) = self.next_gps {
            if next_gps.timestamp > timestamp {
                break;
            }
            self.advance_gps()?;
        }
        
        // 返回当前GPS数据（如果时间戳匹配）
        if let Some(ref current_gps) = self.current_gps {
            if (current_gps.timestamp - timestamp).abs() < 0.5 {
                return Ok(Some(current_gps.clone()));
            }
        }
        
        Ok(None)
    }
    
    fn parse_gps_packet(buffer: &[u8; 71]) -> Result<GpsData> {
        // 跳过序列号（前8字节）
        let data = &buffer[8..];
        
        let mut offset = 0;
        
        let timestamp = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 16; // 跳过gps_time
        
        let latitude = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let longitude = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let altitude = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let speed = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let heading = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let satellites = data[offset];
        offset += 1;
        
        let hdop = f64::from_le_bytes([
            data[offset], data[offset+1], data[offset+2], data[offset+3],
            data[offset+4], data[offset+5], data[offset+6], data[offset+7]
        ]);
        offset += 8;
        
        let _fix_quality = data[offset];
        offset += 1;
        
        let valid = data[offset];
        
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
}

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
    let converter = StreamingCsvConverter::new(&selected_data.path)?;
    converter.convert_to_csv_streaming(&output_file, include_gps)?;
    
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














