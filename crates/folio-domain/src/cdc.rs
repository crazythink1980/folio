//! 客户端与服务端共享的 FastCDC 分块参数（两侧必须一致，否则内容寻址去重失效）。
//!
//! P8.3 调优：`min=256K / avg=512K / max=2M`（此前 16K/64K/256K），
//! 1GB 文件请求数从 ~1.6 万降到 ~2 千，同时“改 1MB 只传 ~1MB”仍成立。

/// 最小块大小。
pub const CDC_MIN_SIZE: usize = 256 * 1024;
/// 平均块大小。
pub const CDC_AVG_SIZE: usize = 512 * 1024;
/// 最大块大小。
pub const CDC_MAX_SIZE: usize = 2 * 1024 * 1024;
