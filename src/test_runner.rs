use anyhow::Result;
use std::sync::Arc;
use crate::{PerformanceStats, SHOULD_STOP};
use crate::test_utils::test_helpers;

// 独立的测试运行器
pub fn run_tests() -> Result<()> {
    println!("🧪 开始运行AD7982采集系统测试...");
    
    // 重置停止标志
    SHOULD_STOP.store(false, std::sync::atomic::Ordering::Relaxed);
    
    // 运行性能测试
    test_helpers::run_performance_test(10)?; // 10秒测试
    
    println!("✅ 所有测试完成");
    Ok(())
}

// 数据质量验证测试
pub fn run_data_validation_tests() -> Result<()> {
    println!("🔍 开始数据质量验证测试...");
    
    // 测试ADC数据生成
    let mut generator = crate::test_utils::MockAdcGenerator::new(0, 1_000_000);
    let test_data = generator.generate_batch(1000);
    
    if test_helpers::validate_adc_data(&test_data, 0) {
        println!("✅ ADC数据生成测试通过");
    } else {
        println!("❌ ADC数据生成测试失败");
    }
    
    // 测试GPS数据生成
    let mut gps_generator = crate::test_utils::MockGpsGenerator::new();
    let gps_data = gps_generator.next_gps_data();
    
    if test_helpers::validate_gps_data(&gps_data) {
        println!("✅ GPS数据生成测试通过");
    } else {
        println!("❌ GPS数据生成测试失败");
    }
    
    println!("✅ 数据质量验证测试完成");
    Ok(())
}

// 单元测试
#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_adc_data_generation() {
        let mut generator = crate::test_utils::MockAdcGenerator::new(0, 1_000_000);
        let data = generator.generate_batch(100);
        
        assert_eq!(data.len() % 3, 0, "数据长度必须是3的倍数");
        assert!(data.len() > 0, "数据不能为空");
        
        // 验证数据范围
        for i in 0..data.len() / 3 {
            let offset = i * 3;
            let sample = (data[offset] as u32) | 
                       ((data[offset + 1] as u32) << 8) | 
                       ((data[offset + 2] as u32) << 16);
            
            assert!(sample <= 262143, "样本值超出18位范围");
        }
    }
    
    #[test]
    fn test_gps_data_generation() {
        let mut generator = crate::test_utils::MockGpsGenerator::new();
        let gps_data = generator.next_gps_data();
        
        assert!(gps_data.latitude >= -90.0 && gps_data.latitude <= 90.0);
        assert!(gps_data.longitude >= -180.0 && gps_data.longitude <= 180.0);
        assert!(gps_data.satellites <= 20);
        assert!(gps_data.hdop >= 0.0 && gps_data.hdop <= 10.0);
    }
    
    #[test]
    fn test_performance_stats() {
        let stats = Arc::new(PerformanceStats::new());
        
        stats.samples_collected.fetch_add(1000, std::sync::atomic::Ordering::Relaxed);
        stats.bytes_written.fetch_add(2000, std::sync::atomic::Ordering::Relaxed);
        
        assert_eq!(stats.samples_collected.load(std::sync::atomic::Ordering::Relaxed), 1000);
        assert_eq!(stats.bytes_written.load(std::sync::atomic::Ordering::Relaxed), 2000);
    }
} 