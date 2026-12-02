Whiplash Phone Direct 便携版

1. 将 ZIP 完整解压到可写目录。
2. NVIDIA 用户可以先运行 Get-NVIDIA-DLSS.cmd，从 NVIDIA 下载 Streamline 运行库。系统出现 D3D12 运行库错误时，可运行 Get-D3D12.cmd 获取 Agility SDK。
3. 双击 Play-Whiplash.cmd，选择自己的游戏目录中的 game_scarlett_master.exe。以后会沿用选择，也可以用 -Title 指定路径。

默认使用 Series X 模式、4K 输出、DLSS Quality 和 4× 帧生成。DLSS 和帧生成需要对应的运行库、显卡及驱动支持。没有运行库时，启动器会关闭相应功能。此分享包使用标准 NVIDIA 运行库。可在 F1 中调整图形设置，F9 编辑键位。
加油默认用鼠标左键，驾驶油门用 W。初始鼠标灵敏度为 0.8。
手机直接打开 App 时可识别 App 内页面。首页滚轮左右切换 App，App 内滚轮同时模拟方向键和右摇杆上下。
默认关闭按资源预测管线预热、按写入范围刷新和 CPU 上传并行。普通管线缓存、上传列表复用和轻量计时已启用。

启动后会在便携包目录创建 data。键位、游戏路径、存档、日志和管线缓存保存在各自机器上的 data 目录。

检查启动参数可以运行 Play-Whiplash.cmd -Check。程序、对应源码和许可证均在包内。游戏文件需自行提供。

从源码构建
在 Windows x64 上安装 Rust 1.98.1、MSVC C++ 生成工具和 Windows SDK。在包根目录运行：
  set CARGO_PROFILE_DIAG_DEBUG=0
  cargo build --locked --profile diag -p victory --bin whiplash-nvidia --features diagnostics
成品为 target\diag\whiplash-nvidia.exe。


附加权益接口默认返回有效的本地句柄。可用内容取决于使用者提供的游戏文件。
