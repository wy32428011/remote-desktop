use thiserror::Error;

pub type Result<T> = std::result::Result<T, RdError>;

#[derive(Debug, Error)]
pub enum RdError {
    #[error("网络错误: {0}")]
    Network(String),

    #[error("协议错误: {0}")]
    Protocol(String),

    #[error("认证失败: {0}")]
    Auth(String),

    #[error("权限不足: {0}")]
    PermissionDenied(String),

    #[error("屏幕采集错误: {0}")]
    Capture(String),

    #[error("编解码错误: {0}")]
    Codec(String),

    #[error("渲染错误: {0}")]
    Render(String),

    #[error("输入注入错误: {0}")]
    Input(String),

    #[error("音频错误: {0}")]
    Audio(String),

    #[error("剪贴板错误: {0}")]
    Clipboard(String),

    #[error("文件传输错误: {0}")]
    FileTransfer(String),

    #[error("本地存储错误: {0}")]
    Storage(String),

    #[error("安全策略违规: {0}")]
    Security(String),

    #[error("配置无效: {0}")]
    Config(String),

    #[error("操作超时: {0}")]
    Timeout(String),

    #[error("操作已取消: {0}")]
    Cancelled(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}
