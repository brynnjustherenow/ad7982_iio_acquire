#!/bin/bash

echo "🔧 Linux性能优化脚本"
echo "===================="

# 1. 设置CPU性能模式
echo "1. 设置CPU性能模式..."
for cpu in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
    if [ -f "$cpu" ]; then
        echo performance | sudo tee "$cpu" > /dev/null
        echo "  $(dirname "$cpu" | sed 's/.*cpu//'): performance"
    fi
done

# 2. 设置CPU亲和性
echo "2. 设置CPU亲和性..."
# 将当前进程绑定到CPU核心0-2
sudo taskset -cp 0-2 $$

# 3. 设置实时优先级
echo "3. 设置实时优先级..."
# 需要root权限
if [ "$EUID" -eq 0 ]; then
    chrt -f -p 50 $$
    echo "  实时优先级已设置"
else
    echo "  需要root权限设置实时优先级"
fi

# 4. 优化内存管理
echo "4. 优化内存管理..."
echo 0 | sudo tee /proc/sys/vm/swappiness > /dev/null
echo 100 | sudo tee /proc/sys/vm/dirty_ratio > /dev/null
echo 10 | sudo tee /proc/sys/vm/dirty_background_ratio > /dev/null

# 5. 优化磁盘I/O
echo "5. 优化磁盘I/O..."
# 设置I/O调度器为deadline
for disk in /sys/block/sd*/queue/scheduler; do
    if [ -f "$disk" ]; then
        echo deadline | sudo tee "$disk" > /dev/null
        echo "  $(dirname "$disk" | sed 's/.*block\///'): deadline"
    fi
done

# 6. 优化网络
echo "6. 优化网络..."
# 增加网络缓冲区
echo 16777216 | sudo tee /proc/sys/net/core/rmem_max > /dev/null
echo 16777216 | sudo tee /proc/sys/net/core/wmem_max > /dev/null

# 7. 禁用不必要的服务
echo "7. 禁用不必要的服务..."
sudo systemctl stop bluetooth.service 2>/dev/null || true
sudo systemctl stop avahi-daemon.service 2>/dev/null || true
sudo systemctl stop cups.service 2>/dev/null || true

# 8. 设置IRQ亲和性
echo "8. 设置IRQ亲和性..."
# 将网络和存储IRQ绑定到特定CPU
for irq in /proc/irq/*/smp_affinity_list; do
    if [ -f "$irq" ]; then
        echo 0-2 | sudo tee "$irq" > /dev/null 2>/dev/null || true
    fi
done

# 9. 优化文件系统
echo "9. 优化文件系统..."
# 设置文件系统缓存
echo 90 | sudo tee /proc/sys/vm/vfs_cache_pressure > /dev/null

# 10. 检查IIO设备
echo "10. 检查IIO设备..."
if [ -d "/sys/bus/iio/devices" ]; then
    echo "  IIO设备列表:"
    ls -la /sys/bus/iio/devices/
    
    echo "  IIO缓冲区状态:"
    for dev in /sys/bus/iio/devices/iio:device*; do
        if [ -d "$dev/buffer" ]; then
            echo "    $(basename "$dev"):"
            cat "$dev/buffer/length" 2>/dev/null || echo "      无buffer支持"
            cat "$dev/buffer/enable" 2>/dev/null || echo "      buffer未启用"
        fi
    done
else
    echo "  未找到IIO设备"
fi

echo ""
echo "✅ Linux性能优化完成！"
echo "建议以root权限运行以获得最佳效果" 