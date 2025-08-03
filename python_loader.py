#!/usr/bin/env python3
"""
AD7982 ADC数据加载器
使用方法: python python_loader.py data.bin
"""

import numpy as np
import matplotlib.pyplot as plt
import struct
import sys
from pathlib import Path

def load_adc_data(filename):
    """加载AD7982 ADC二进制数据"""
    
    print(f"正在加载ADC数据: {filename}")
    
    with open(filename, "rb") as f:
        # 读取文件头 (32字节)
        magic = f.read(8).decode("ascii")
        if magic != "ADC_DATA":
            raise ValueError(f"文件格式错误: 魔数 '{magic}' != 'ADC_DATA'")
        
        version = struct.unpack("<I", f.read(4))[0]
        sample_rate = struct.unpack("<I", f.read(4))[0]
        num_channels = struct.unpack("<I", f.read(4))[0]
        base_timestamp = struct.unpack("<Q", f.read(8))[0]
        gps_flag = struct.unpack("<I", f.read(4))[0]
        
        print(f"文件版本: {version}")
        print(f"采样率: {sample_rate} Hz")
        print(f"通道数: {num_channels}")
        print(f"GPS数据: {'Yes' if gps_flag else 'No'}")
        
        # 计算数据记录数
        current_pos = f.tell()
        f.seek(0, 2)  # 移到文件末尾
        file_size = f.tell()
        f.seek(current_pos)  # 回到数据开始位置
        
        record_size = 20  # 8字节时间戳 + 3*4字节ADC
        num_records = (file_size - current_pos) // record_size
        
        print(f"数据记录数: {num_records}")
        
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
                print(f"已读取: {(end_idx/num_records)*100:.1f}%")
    
    # 转换时间戳为相对时间(秒)
    time_sec = (timestamps - timestamps[0]).astype(np.float64) / 1e9
    
    # 构建返回字典
    data = {
        "timestamps_ns": timestamps,
        "time_sec": time_sec,
        "ch0": ch0,
        "ch1": ch1,
        "ch2": ch2,
        "sample_rate": sample_rate,
        "num_samples": len(timestamps)
    }
    
    print("✅ 数据加载完成!")
    print(f"📊 样本数: {data['num_samples']}")
    print(f"⏱️  时长: {time_sec[-1]:.2f} 秒")
    
    return data

def plot_preview(data, duration=1.0, start_time=0.0):
    """绘制数据预览"""
    
    # 计算时间范围
    mask = (data["time_sec"] >= start_time) & (data["time_sec"] <= start_time + duration)
    
    if not np.any(mask):
        print(f"警告: 在时间范围 {start_time}-{start_time + duration} 秒内没有数据")
        return
    
    time_subset = data["time_sec"][mask]
    ch0_subset = data["ch0"][mask]
    ch1_subset = data["ch1"][mask]
    ch2_subset = data["ch2"][mask]
    
    fig, axes = plt.subplots(3, 1, figsize=(12, 10))
    fig.suptitle(f"ADC数据预览 ({start_time:.1f}-{start_time + duration:.1f} 秒)")
    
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
    plt.title(f"{channel.upper()} 频谱分析")
    plt.xlabel("频率 (Hz)")
    plt.ylabel("幅度")
    plt.grid(True)
    plt.show()
    
    return positive_freqs, magnitude

if __name__ == "__main__":
    if len(sys.argv) < 2:
        print("使用方法: python python_loader.py <data_file.bin>")
        sys.exit(1)
    
    filename = sys.argv[1]
    
    # 加载数据
    print("加载ADC数据...")
    data = load_adc_data(filename)
    
    print("\n绘制数据预览...")
    plot_preview(data)
    
    print("\n进行频谱分析...")
    freqs, mag = fft_analysis(data, "ch0", max_freq=50000)  # 分析到50kHz
    
    print("\n数据访问示例:")
    print("data['ch0']     - 通道0数据")
    print("data['time_sec'] - 时间戳(秒)")
    print("plot_preview(data) - 绘制预览")
    print("fft_analysis(data, 'ch1') - 频谱分析")