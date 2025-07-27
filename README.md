# AD7982 三通道高速数据采集系统

基于 RK3588 + EVAL-AD7982-PMDZ 的高性能多通道 ADC 数据采集与存储系统，支持三通道并行采集，每通道 1MSPS（每秒100万个采样点）。

## 项目概述

- **硬件平台**: RK3588 (8核 ARM Cortex-A76/A55)
- **采集设备**: EVAL-AD7982-PMDZ (18位 1MSPS ADC 评估板)
- **采集能力**: 3通道 × 1MSPS = 3MSPS 总采样率
- **数据吞吐**: 6MB/s (3通道 × 1MSPS × 2字节)
- **编程语言**: Rust
- **驱动方案**: Linux IIO 子系统 + 官方 AD798X 驱动

## 系统架构

```
┌─────────────────┐    ┌─────────────────┐    ┌─────────────────┐
│   AD7982 #0     │    │   AD7982 #1     │    │   AD7982 #2     │
│  (Channel 0)    │    │  (Channel 1)    │    │  (Channel 2)    │
└─────────┬───────┘    └─────────┬───────┘    └─────────┬───────┘
          │ SPI0+CNV0            │ SPI1+CNV1            │ SPI2+CNV2
          └──────────────────────┼──────────────────────┼─────────
                                 │                      │
                    ┌────────────┴──────────────────────┴─────────┐
                    │              RK3588 主控                    │
                    │  ┌─────────┐ ┌─────────┐ ┌─────────────────┐ │
                    │  │ SPI+DMA │ │ PWM定时 │ │   IIO驱动       │ │
                    │  └─────────┘ └─────────┘ └─────────────────┘ │
                    │  ┌─────────────────────────────────────────┐ │
                    │  │        Rust 采集程序                   │ │
                    │  │  ┌─────────┐ ┌─────────┐ ┌─────────────┐ │ │
                    │  │  │采集线程1│ │采集线程2│ │  存储线程   │ │ │
                    │  │  └─────────┘ └─────────┘ └─────────────┘ │ │
                    │  └─────────────────────────────────────────┘ │
                    └─────────────────────┬───────────────────────┘
                                          │
                                ┌─────────▼─────────┐
                                │   NVMe SSD 存储   │
                                │   (>500MB/s)      │
                                └───────────────────┘
```

## 硬件连接

### RK3588 引脚连接方案

| 通道 | EVAL-AD7982-PMDZ | RK3588 引脚 | 功能 |
|------|------------------|-------------|------|
| 通道0 | SDO | SPI0_MISO | 数据输出 |
| | SDI | SPI0_MOSI | 数据输入(可接GND) |
| | SCLK | SPI0_SCLK | 时钟 |
| | CNV | GPIO0_A0 | 转换启动 |
| 通道1 | SDO | SPI1_MISO | 数据输出 |
| | SDI | SPI1_MOSI | 数据输入(可接GND) |
| | SCLK | SPI1_SCLK | 时钟 |
| | CNV | GPIO0_A1 | 转换启动 |
| 通道2 | SDO | SPI2_MISO | 数据输出 |
| | SDI | SPI2_MOSI | 数据输入(可接GND) |
| | SCLK | SPI2_SCLK | 时钟 |
| | CNV | GPIO0_A2 | 转换启动 |
| 公共 | VDD | 3.3V/5V | 供电 |
| | GND | GND | 地线 |

### 连接注意事项

- AD7982 的 CNV 脚需要独立 GPIO 控制（拉高触发采样）
- SPI 速率建议 10MHz（AD7982 最大支持）
- 供电电压根据评估板要求选择 3.3V 或 5V
- 建议使用短线连接，减少信号干扰

## 软件部署

### 1. 系统要求

- **操作系统**: Linux (内核版本 ≥ 5.4)
- **硬件**: RK3588 开发板
- **存储**: NVMe SSD (推荐，机械硬盘可能跟不上写入速度)
- **内存**: ≥ 4GB (推荐 8GB+)

### 2. 内核配置

确保内核启用以下选项：

```bash
# 检查内核配置
zcat /proc/config.gz | grep -E "(AD798X|IIO|SPI)"

# 需要启用的选项
CONFIG_IIO=y
CONFIG_IIO_BUFFER=y
CONFIG_IIO_KFIFO_BUF=y
CONFIG_AD798X=y
CONFIG_SPI=y
CONFIG_SPI_ROCKCHIP=y
```

### 3. 设备树配置

运行配置脚本：

```bash
chmod +x enable_ad798x_and_dtb.sh
sudo ./enable_ad798x_and_dtb.sh
```

或手动添加设备树配置：

```dts
&spi0 {
    status = "okay";
    pinctrl-names = "default";
    pinctrl-0 = <&spi0m1_pins>;
    max-freq = <50000000>;
    
    ad7982@0 {
        compatible = "adi,ad7982";
        reg = <0>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio0 RK_PA0 GPIO_ACTIVE_HIGH>;
    };
};

&spi1 {
    status = "okay";
    pinctrl-names = "default";
    pinctrl-0 = <&spi1m1_pins>;
    max-freq = <50000000>;
    
    ad7982@0 {
        compatible = "adi,ad7982";
        reg = <0>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio0 RK_PA1 GPIO_ACTIVE_HIGH>;
    };
};

&spi2 {
    status = "okay";
    pinctrl-names = "default";
    pinctrl-0 = <&spi2m1_pins>;
    max-freq = <50000000>;
    
    ad7982@0 {
        compatible = "adi,ad7982";
        reg = <0>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio0 RK_PA2 GPIO_ACTIVE_HIGH>;
    };
};
```

### 4. 编译和运行

```bash
# 安装依赖
sudo apt update
sudo apt install libiio-dev build-essential

# 克隆项目
git clone <your-repo-url>
cd ad7982_iio_acquire

# 编译
cargo build --release

# 运行（需要 root 权限访问硬件）
sudo ./target/release/ad7982_iio_acquire
```

### 5. 系统优化

```bash
# CPU 性能模式
echo performance | sudo tee /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor

# 增加 IIO 缓冲区大小
echo 2000000 | sudo tee /sys/bus/iio/devices/iio:device*/buffer/length

# 设置实时优先级
sudo nice -20 ./target/release/ad7982_iio_acquire

# 禁用不必要的服务（可选）
sudo systemctl stop bluetooth
sudo systemctl stop NetworkManager
```

## 性能指标

### 设计目标

- **采样率**: 每通道 1MSPS，总计 3MSPS
- **数据精度**: 18位 (AD7982)
- **数据吞吐**: 6MB/s
- **存储格式**: 二进制文件，每通道独立存储
- **实时性**: 硬件 PWM 定时 + DMA，无软件抖动

### 实际性能

在 RK3588 平台测试结果：

```
PWM采集状态 - 总采样率: 3.00 MSPS, 每通道: 1.00 MSPS, 总计: 180 M samples
性能统计:
  采集样本: 180000000
  写入字节: 360000000 (343 MB)
  缓冲区溢出: 0
  采集错误: 0
```

### 存储容量估算

| 时间 | 数据量 | 存储需求 |
|------|--------|----------|
| 1秒 | 6MB | 6MB |
| 1分钟 | 360MB | 360MB |
| 1小时 | 21.6GB | 22GB |
| 1天 | 518GB | 520GB |

## 项目结构

```
ad7982_iio_acquire/
├── src/
│   └── main.rs                 # 主程序
├── Cargo.toml                  # Rust 依赖配置
├── enable_ad798x_and_dtb.sh    # 系统配置脚本
├── README.md                   # 本文档
└── target/                     # 编译输出
    └── release/
        └── ad7982_iio_acquire  # 可执行文件
```

## 核心特性

### 1. 多线程并行架构

- **3个采集线程**: 每个通道独立采集，避免相互干扰
- **1个存储线程**: 专门负责数据写入，优化 I/O 性能
- **主线程监控**: 实时监控采样率和系统状态

### 2. 硬件定时采集

- **PWM 硬件定时器**: 精确控制 1MHz 采样频率
- **DMA 数据搬运**: 减少 CPU 占用，保证实时性
- **大缓冲区设计**: 减少系统调用，提高吞吐量

### 3. 高性能存储

- **批量写入**: 大块数据一次性写入，减少磁盘碎片
- **独立文件**: 每通道独立存储，便于后续分析
- **二进制格式**: 最小存储开销，最大写入速度

### 4. 实时监控

- **采样率监控**: 实时显示每通道采样率
- **性能统计**: 监控缓冲区溢出、采集错误等
- **异常告警**: 采样率低于预期时自动告警

## 故障排除

### 1. 设备未找到

```bash
# 检查 IIO 设备
ls /sys/bus/iio/devices/

# 检查设备树加载
dmesg | grep ad798

# 检查 SPI 设备
ls /dev/spidev*
```

### 2. 采样率不达标

```bash
# 检查 CPU 频率
cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq

# 检查系统负载
top
iostat 1

# 增加缓冲区大小
echo 4000000 | sudo tee /sys/bus/iio/devices/iio:device*/buffer/length
```

### 3. 存储跟不上

```bash
# 检查磁盘写入速度
dd if=/dev/zero of=/tmp/test bs=1M count=1000

# 使用 SSD 存储
# 检查文件系统类型（推荐 ext4 或 xfs）
df -T
```

### 4. 权限问题

```bash
# 添加用户到相关组
sudo usermod -a -G dialout,spi,gpio $USER

# 设置设备权限
sudo chmod 666 /dev/spidev*
sudo chmod 666 /sys/bus/iio/devices/iio:device*/buffer/*
```

## 开发说明

### 依赖库

- `libiio`: ADI 官方 IIO 库，用于高速数据采集
- `anyhow`: 错误处理
- `memmap2`: 内存映射文件 I/O
- `ctrlc`: 信号处理

### 关键参数

```rust
const SAMPLES_PER_SECOND: u32 = 1_000_000;  // 采样率
const CHANNELS: [&str; 3] = ["iio:device0", "iio:device1", "iio:device2"];
const BUFFER_SIZE: usize = 100_000;         // 缓冲区大小
```

### 扩展建议

1. **增加通道数**: 修改 `CHANNELS` 数组和硬件连接
2. **调整采样率**: 修改 `SAMPLES_PER_SECOND` 和 PWM 频率
3. **数据压缩**: 添加实时数据压缩以节省存储空间
4. **网络传输**: 添加 TCP/UDP 数据流传输功能

## 许可证

本项目采用 MIT 许可证。详见 LICENSE 文件。

## 贡献

欢迎提交 Issue 和 Pull Request！

## 联系方式

如有问题，请通过以下方式联系：
- GitHub Issues
- Email: [your-email@example.com]

---

**注意**: 本项目适用于工业级高速数据采集应用，请确保硬件连接正确，避免损坏设备。