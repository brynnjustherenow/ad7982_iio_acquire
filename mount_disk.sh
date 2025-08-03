# 创建挂载点
sudo mkdir -p /mnt/data_storage

# 挂载硬盘
sudo mount /dev/ext_disk /mnt/data_storage

# 检查挂载状态
df -h | grep data_storage

# 设置权限（重要！）
sudo chown -R $USER:$USER /mnt/data_storage
sudo chmod 755 /mnt/data_storage

echo "硬盘已挂载到 /mnt/data_storage"