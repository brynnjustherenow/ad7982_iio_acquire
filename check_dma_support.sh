#!/bin/bash

echo "=== 检查DMA支持 ==="

# 1. 检查内核DMA配置
echo "1. 内核DMA配置:"
zcat /proc/config.gz | grep -E "CONFIG_DMA|CONFIG_SPI_DMA"

# 2. 检查SPI DMA支持
echo "2. SPI DMA支持:"
cat /sys/class/spi_master/spi*/dma_*

# 3. 检查IIO设备DMA状态
echo "3. IIO设备DMA状态:"
for dev in /sys/bus/iio/devices/iio:device*; do
    if [ -d "$dev" ]; then
        echo "设备: $(basename $dev)"
        cat $dev/buffer/length 2>/dev/null || echo "  无buffer支持"
        cat $dev/buffer/enable 2>/dev/null || echo "  buffer未启用"
    fi
done

# 4. 检查DMA使用情况
echo "4. DMA使用情况:"
cat /proc/interrupts | grep -i dma