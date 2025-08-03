function data = load_adc_data(filename)
%% 加载AD7982 ADC数据
%% 使用方法: data = load_adc_data('data.bin');

if nargin < 1
    error('请提供文件名: data = load_adc_data(''filename.bin'')');
end

fprintf('正在加载ADC数据: %s\n', filename);

% 打开二进制文件
fid = fopen(filename, 'rb');
if fid == -1
    error('无法打开文件: %s', filename);
end

try
    % 读取文件头 (32字节)
    magic = fread(fid, 8, 'char=>char')';
    if ~strcmp(magic, 'ADC_DATA')
        error('文件格式错误: 魔数不匹配');
    end
    
    version = fread(fid, 1, 'uint32');
    sample_rate = fread(fid, 1, 'uint32');
    num_channels = fread(fid, 1, 'uint32');
    base_timestamp = fread(fid, 1, 'uint64');
    gps_flag = fread(fid, 1, 'uint32');
    
    fprintf('文件版本: %d\n', version);
    fprintf('采样率: %d Hz\n', sample_rate);
    fprintf('通道数: %d\n', num_channels);
    fprintf('GPS数据: %s\n', iff(gps_flag, 'Yes', 'No'));
    
    % 计算数据记录数
    current_pos = ftell(fid);
    fseek(fid, 0, 'eof');
    file_size = ftell(fid);
    fseek(fid, current_pos, 'bof');
    
    record_size = 20; % 8字节时间戳 + 3*4字节ADC
    num_records = (file_size - current_pos) / record_size;
    
    fprintf('数据记录数: %d\n', num_records);
    
    % 预分配数组
    timestamps = zeros(num_records, 1, 'uint64');
    ch0 = zeros(num_records, 1, 'uint32');
    ch1 = zeros(num_records, 1, 'uint32');
    ch2 = zeros(num_records, 1, 'uint32');
    
    % 批量读取数据
    batch_size = 100000;
    for i = 1:batch_size:num_records
        end_idx = min(i + batch_size - 1, num_records);
        batch_count = end_idx - i + 1;
        
        % 读取批次数据 (每记录5个uint32)
        raw_data = fread(fid, [5, batch_count], 'uint32');
        
        if size(raw_data, 2) < batch_count
            fprintf('警告: 数据读取不完整\n');
            break;
        end
        
        % 重建64位时间戳
        timestamps(i:end_idx) = raw_data(1, :) + bitshift(uint64(raw_data(2, :)), 32);
        
        ch0(i:end_idx) = raw_data(3, :);
        ch1(i:end_idx) = raw_data(4, :);
        ch2(i:end_idx) = raw_data(5, :);
        
        if mod(i, 500000) == 1
            fprintf('已读取: %.1f%%\n', (end_idx/num_records)*100);
        end
    end
    
    fclose(fid);
    
    % 转换时间戳为相对时间(秒)
    time_sec = double(timestamps - timestamps(1)) / 1e9;
    
    % 构建返回结构
    data.timestamps_ns = timestamps;
    data.time_sec = time_sec;
    data.ch0 = ch0;
    data.ch1 = ch1;
    data.ch2 = ch2;
    data.sample_rate = sample_rate;
    data.num_samples = length(timestamps);
    
    fprintf('✅ 数据加载完成!\n');
    fprintf('📊 样本数: %d\n', data.num_samples);
    fprintf('⏱️  时长: %.2f 秒\n', time_sec(end));
    
catch ME
    fclose(fid);
    rethrow(ME);
end

end

function result = iff(condition, true_val, false_val)
    if condition
        result = true_val;
    else
        result = false_val;
    end
end

%% 使用示例:
%% data = load_adc_data('data.bin');
%% plot(data.time_sec, double(data.ch0));
%% title('Channel 0 ADC Data');
%% xlabel('Time (seconds)');
%% ylabel('ADC Value');