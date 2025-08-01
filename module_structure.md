# AD7982项目模块结构重构

## 📁 新的文件结构

```
src/
├── main.rs              # 主程序文件（硬件相关代码）
├── test_utils.rs        # 测试工具模块（测试相关代码）
└── test_runner.rs       # 测试运行器模块（独立测试）
```

## 🔄 重构内容

### 1. **main.rs** - 主程序文件
**保留内容：**
- 硬件相关的IIO设备操作
- PWM控制器
- 高性能存储线程
- 真实GPS采集
- 系统配置和常量

**移除内容：**
- MockAdcGenerator（移到test_utils.rs）
- MockGpsGenerator（移到test_utils.rs）
- mock_adc_acquisition_thread（移到test_utils.rs）
- 测试相关的GPS线程

### 2. **test_utils.rs** - 测试工具模块
**新增内容：**
- `MockAdcGenerator` - 模拟ADC数据生成器
- `MockGpsGenerator` - 模拟GPS数据生成器
- `mock_adc_acquisition_thread` - 模拟ADC采集线程
- `mock_gps_thread` - 模拟GPS线程
- `test_helpers` - 测试辅助函数
  - `validate_adc_data()` - 验证ADC数据质量
  - `validate_gps_data()` - 验证GPS数据质量
  - `run_performance_test()` - 运行性能测试

### 3. **test_runner.rs** - 测试运行器模块
**新增内容：**
- `run_tests()` - 运行完整测试套件
- `run_data_validation_tests()` - 运行数据质量验证
- 单元测试模块

## 🎯 重构优势

### 1. **代码分离**
- **硬件代码**和**测试代码**完全分离
- 主程序专注于真实的硬件操作
- 测试代码独立管理，便于维护

### 2. **模块化设计**
- 每个模块职责明确
- 便于单元测试
- 代码复用性更好

### 3. **易于维护**
- 测试代码不会影响主程序逻辑
- 可以独立运行测试
- 便于添加新的测试功能

## 🚀 使用方法

### 运行主程序
```bash
# 硬件模式
cargo run

# 测试模式
ADC_TEST_MODE=1 cargo run
```

### 运行测试
```bash
# 运行单元测试
cargo test

# 运行性能测试
cargo run --bin test_runner
```

### 运行数据验证
```rust
use crate::test_runner;

fn main() -> Result<()> {
    test_runner::run_data_validation_tests()?;
    Ok(())
}
```

## 📊 模块依赖关系

```
main.rs
├── test_utils.rs (测试工具)
└── test_runner.rs (测试运行器)
    └── test_utils.rs (依赖测试工具)
```

## 🔧 配置说明

### 测试模式配置
```rust
// 在main.rs中
pub const TEST_MODE: bool = false; // 可通过环境变量覆盖

// 在test_utils.rs中
use crate::{SAMPLES_PER_SECOND, BUFFER_SIZE, SHOULD_STOP};
```

### 环境变量
```bash
# 启用测试模式
export ADC_TEST_MODE=1

# 运行测试
cargo test
```

## 📋 测试功能

### 1. **数据生成测试**
- 模拟18位ADC数据生成
- 模拟GPS轨迹数据生成
- 数据格式验证

### 2. **性能测试**
- 采样率测试
- 数据吞吐量测试
- 内存使用测试

### 3. **质量验证**
- ADC数据范围检查
- GPS坐标有效性检查
- 数据完整性验证

## 🎉 总结

通过这次重构，我们实现了：

1. ✅ **代码分离** - 硬件代码和测试代码完全分离
2. ✅ **模块化** - 每个模块职责明确
3. ✅ **可维护性** - 代码结构更清晰
4. ✅ **可测试性** - 便于添加新测试
5. ✅ **可扩展性** - 便于添加新功能

这样的结构使得项目更加专业和易于维护！ 