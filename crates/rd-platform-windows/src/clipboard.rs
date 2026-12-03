#[cfg(target_os = "windows")]
use rd_core::RdError;
use rd_core::Result;

pub fn clipboard_sequence_number() -> u32 {
    #[cfg(target_os = "windows")]
    unsafe {
        windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

pub fn read_clipboard_text(max_bytes: usize) -> Result<Option<String>> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::CF_UNICODETEXT;

        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
                return Ok(None);
            }
            OpenClipboard(None)
                .map_err(|e| RdError::Clipboard(format!("打开剪贴板失败: {e}")))?;
            let read_res = (|| -> Result<Option<String>> {
                let handle = GetClipboardData(CF_UNICODETEXT.0 as u32)
                    .map_err(|e| RdError::Clipboard(format!("读取剪贴板句柄失败: {e}")))?;
                let hglobal = HGLOBAL(handle.0);
                let byte_size = GlobalSize(hglobal);
                let ptr = GlobalLock(hglobal) as *const u16;
                if ptr.is_null() {
                    return Ok(None);
                }
                let max_u16 = (byte_size / 2).min(max_bytes + 1);
                let slice = std::slice::from_raw_parts(ptr, max_u16);
                let nul = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let text = String::from_utf16_lossy(&slice[..nul]);
                let _ = GlobalUnlock(hglobal);
                if text.len() > max_bytes {
                    return Err(RdError::Clipboard(format!(
                        "本机剪贴板文本超出 {} 字节限制",
                        max_bytes
                    )));
                }
                Ok(Some(text))
            })();
            let _ = CloseClipboard();
            read_res
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = max_bytes;
        Ok(None)
    }
}

pub fn write_clipboard_text(text: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        use windows::Win32::System::Ole::CF_UNICODETEXT;

        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes_len = utf16.len() * std::mem::size_of::<u16>();

        unsafe {
            OpenClipboard(None)
                .map_err(|e| RdError::Clipboard(format!("打开剪贴板写入失败: {e}")))?;
            let res = (|| -> Result<()> {
                EmptyClipboard()
                    .map_err(|e| RdError::Clipboard(format!("清空剪贴板失败: {e}")))?;
                let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len)
                    .map_err(|e| RdError::Clipboard(format!("分配全局内存失败: {e}")))?;
                let ptr = GlobalLock(hmem) as *mut u16;
                if ptr.is_null() {
                    return Err(RdError::Clipboard("GlobalLock 返回空指针".into()));
                }
                std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)))
                    .map_err(|e| RdError::Clipboard(format!("写入 CF_UNICODETEXT 失败: {e}")))?;
                Ok(())
            })();
            let _ = CloseClipboard();
            res
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
        Ok(())
    }
}
