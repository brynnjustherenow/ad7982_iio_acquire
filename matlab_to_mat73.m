function matlab_to_mat73(bin_file, mat_file)
%% 将二进制数据转换为MAT v7.3格式
%% 使用方法: matlab_to_mat73('data.bin', 'data.mat')

if nargin < 2
    error('使用方法: matlab_to_mat73(''input.bin'', ''output.mat'')');
end

fprintf('正在转换为MAT v7.3格式...\n');
fprintf('输入文件: %s\n', bin_file);
fprintf('输出文件: %s\n', mat_file);

% 加载二进制数据
data = load_adc_data(bin_file);

% 保存为MAT v7.3格式 (支持压缩)
save(mat_file, '-struct', 'data', '-v7.3', '-nocompression');

fprintf('转换完成: %s\n', mat_file);

% 删除临时文件（如果是临时文件）
if contains(bin_file, '_temp')
    if exist(bin_file, 'file')
        delete(bin_file);
        fprintf('已删除临时文件: %s\n', bin_file);
    end
end

end