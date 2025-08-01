#!/bin/bash

echo "🧪 AD7982采集系统性能测试"
echo "=========================="

# 设置测试模式
export ADC_TEST_MODE=1

# 清理旧文件
rm -f *.bin *.csv

# 编译
echo "📦 编译项目..."
cargo build --release

if [ $? -ne 0 ]; then
    echo "❌ 编译失败"
    exit 1
fi

echo "✅ 编译成功"

# 运行测试（30秒）
echo "🚀 开始30秒性能测试..."
timeout 30s ./target/release/ad7982_iio_acquire

echo ""
echo "📊 测试结果分析:"
echo "================"

# 检查生成的文件
for file in ch0_1msps_data.bin ch1_1msps_data.bin ch2_1msps_data.bin gps_data.bin; do
    if [ -f "$file" ]; then
        size=$(stat -c%s "$file")
        size_mb=$((size / 1024 / 1024))
        echo "✅ $file: ${size_mb}MB (${size} bytes)"
        
        # 计算采样率
        if [[ $file == ch*_data.bin ]]; then
            samples=$((size / 2))  # 2字节/样本
            rate=$((samples / 30)) # 30秒测试
            rate_msps=$(echo "scale=2; $rate / 1000000" | bc -l)
            echo "   📈 采样率: ${rate_msps} MSPS"
        elif [[ $file == gps_data.bin ]]; then
            packets=$((size / 71))  # 71字节/包
            echo "   📍 GPS包数: $packets"
        fi
    else
        echo "❌ $file: 未生成"
    fi
done

# 计算总数据量
total_size=$(du -sb *.bin 2>/dev/null | awk '{sum+=$1} END {print sum}')
if [ ! -z "$total_size" ]; then
    total_mb=$((total_size / 1024 / 1024))
    throughput=$((total_mb / 30))
    echo ""
    echo "📈 总体性能:"
    echo "   总数据量: ${total_mb}MB"
    echo "   平均吞吐: ${throughput}MB/s"
fi

echo ""
echo "🔍 可以用以下命令分析数据:"
echo "   hexdump -C ch0_1msps_data.bin | head"
echo "   hexdump -C gps_data.bin | head"