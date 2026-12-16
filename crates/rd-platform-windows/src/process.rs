//! Process supervision helpers (Windows Job Objects with `KILL_ON_JOB_CLOSE` and hidden console flags).

/// Win32 `CREATE_NO_WINDOW` creation flag so background helper processes (such as `cloudflared`)
/// never flash a console window on Windows desktops.
pub const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

/// RAII guard backed by a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Any child process assigned via [`ChildJobGuard::assign_pid`] is automatically terminated by the
/// OS kernel when this guard is dropped OR if the parent process exits/crashes unexpectedly.
pub struct ChildJobGuard {
    #[cfg(target_os = "windows")]
    raw_handle: isize,
}

impl std::fmt::Debug for ChildJobGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildJobGuard").finish()
    }
}

impl ChildJobGuard {
    pub fn new() -> Option<Self> {
        #[cfg(target_os = "windows")]
        {
            use std::mem::size_of;
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::JobObjects::{
                CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            };

            unsafe {
                let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const std::ffi::c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
                .is_err()
                {
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(Self {
                    raw_handle: job.0 as isize,
                })
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Some(Self {})
        }
    }

    pub fn assign_pid(&self, pid: u32) -> anyhow::Result<()> {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::JobObjects::AssignProcessToJobObject;
            use windows::Win32::System::Threading::{
                OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            };

            unsafe {
                let proc_h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
                    .map_err(|e| anyhow::anyhow!("OpenProcess(pid={pid}) 失败: {e}"))?;
                let job_h = HANDLE(self.raw_handle as *mut std::ffi::c_void);
                let assign_res = AssignProcessToJobObject(job_h, proc_h);
                let _ = CloseHandle(proc_h);
                assign_res.map_err(|e| {
                    anyhow::anyhow!("AssignProcessToJobObject(pid={pid}) 失败: {e}")
                })?;
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = pid;
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        if self.raw_handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.raw_handle as *mut std::ffi::c_void));
            }
            self.raw_handle = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_job_guard_constructs_and_drops_cleanly() {
        let mut guard = ChildJobGuard::new();
        assert!(guard.is_some());
        let _ = guard.take();
    }
}
