#!/bin/bash

echo "==== 1. 检查内核ad798x驱动支持 ===="
zcat /proc/config.gz | grep AD798X

echo
echo "==== 2. 检查并提示如何使能ad798x驱动 ===="
echo "如果未使能，请在内核配置中选中："
echo "Device Drivers -> Industrial I/O support -> Analog to digital converters -> Analog Devices AD798x"
echo "并重新编译内核或模块。"

echo
echo "==== 3. 自动插入设备树片段（请根据实际平台调整路径） ===="
DTB_SRC=\"/boot/dts/imx6q.dts\"   # 示例路径，请根据实际情况修改
DTB_BAK=\"/boot/dts/imx6q.dts.bak\"
if [ -f \"$DTB_SRC\" ]; then
    cp \"$DTB_SRC\" \"$DTB_BAK\"
    echo \"\\n// AD7982 设备树片段\" >> \"$DTB_SRC\"
    cat <<EOF >> \"$DTB_SRC\"
&spi1 {
    status = \"okay\";
    ad7982@0 {
        compatible = \"adi,ad7982\";
        reg = <0>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio1 10 GPIO_ACTIVE_HIGH>;
    };
    ad7982@1 {
        compatible = \"adi,ad7982\";
        reg = <1>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio1 11 GPIO_ACTIVE_HIGH>;
    };
    ad7982@2 {
        compatible = \"adi,ad7982\";
        reg = <2>;
        spi-max-frequency = <10000000>;
        cnv-gpios = <&gpio1 12 GPIO_ACTIVE_HIGH>;
    };
};
EOF
    echo \"设备树片段已追加，请重新编译设备树并重启。\"
    echo \"例如：dtc -I dts -O dtb -o /boot/dtbs/imx6q.dtb /boot/dts/imx6q.dts\"
else
    echo \"未找到设备树源文件，请手动插入设备树片段。\"
fi

echo
echo \"==== 4. 重启后再次运行环境检查脚本 ====\"