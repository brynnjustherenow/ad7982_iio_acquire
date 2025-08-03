#!/bin/bash

# 警告：这会删除硬盘上的所有数据！
echo "警告：即将格式化 /dev/ext_disk，所有数据将被删除！"
read -p "确认继续？(yes/no): " confirm

if [ "$confirm" = "yes" ]; then
    # 格式化为ext4文件系统
    sudo mkfs.ext4 /dev/ext_disk
    
    # 创建挂载点
    sudo mkdir -p /mnt/data_storage
    
    # 挂载
    sudo mount /dev/ext_disk /mnt/data_storage
    
    # 设置权限
    sudo chown -R $USER:$USER /mnt/data_storage
    sudo chmod 755 /mnt/data_storage
    
    echo "格式化完成，已挂载到 /mnt/data_storage"
else
    echo "操作已取消"
fi