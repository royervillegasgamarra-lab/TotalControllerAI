//! Starting a process so that nothing of it can be left behind.

use std::io::{Read, Write};
use std::path::Path;

use exo_core::Result;

pub type Pipes = Vec<Box<dyn Read + Send>>;
pub type Input = Box<dyn Write + Send>;

#[cfg(not(windows))]
pub use posix::Running;
#[cfg(windows)]
pub use win::Running;

#[cfg(not(windows))]
mod posix {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    use exo_core::ExoError;
    use exo_core::proc::clean_env;

    use super::*;

    pub struct Running(Child);

    impl Running {
        pub fn spawn(
            program: &Path,
            args: &[String],
            cwd: &Path,
            terminal: bool,
        ) -> Result<(Self, Pipes, Input)> {
            if terminal {
                return Err(ExoError::InvalidInput(
                    "interactive terminals are only available on Windows for now".to_string(),
                ));
            }
            let mut cmd = Command::new(program);
            cmd.args(args)
                .current_dir(cwd)
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            clean_env(&mut cmd);
            let mut child = cmd.spawn()?;
            let mut pipes: Pipes = Vec::new();
            pipes.extend(
                child
                    .stdout
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
            );
            pipes.extend(
                child
                    .stderr
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
            );
            let input = child
                .stdin
                .take()
                .ok_or_else(|| ExoError::InvalidInput("no standard input".to_string()))?;
            Ok((Self(child), pipes, Box::new(input)))
        }

        pub fn exit_code(&mut self) -> Option<i32> {
            match self.0.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                Err(_) => Some(-1),
            }
        }

        pub fn close_console(&mut self) {}

        pub fn kill(&mut self) {
            // The whole group that `process_group` created.
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use exo_core::ExoError;
    use exo_core::proc::env_changes;
    use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
        PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::*;

    pub struct Running {
        process: OwnedHandle,
        job: OwnedHandle,
        console: Option<HPCON>,
    }

    // The console handle is only used by whoever owns this value.
    unsafe impl Send for Running {}

    fn raw(handle: &OwnedHandle) -> HANDLE {
        HANDLE(handle.as_raw_handle())
    }

    fn owned(handle: HANDLE) -> OwnedHandle {
        // Only called with handles that the system has just handed over.
        unsafe { OwnedHandle::from_raw_handle(handle.0) }
    }

    fn failed(what: &str) -> impl Fn(windows::core::Error) -> ExoError + '_ {
        move |e| ExoError::InvalidInput(format!("{what} failed: {e}"))
    }

    fn pipe() -> Result<(OwnedHandle, OwnedHandle)> {
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: true.into(),
            ..Default::default()
        };
        unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0) }
            .map_err(failed("creating a pipe"))?;
        Ok((owned(read), owned(write)))
    }

    /// Ours: the child must not receive it.
    fn keep(handle: OwnedHandle) -> Result<File> {
        unsafe { SetHandleInformation(raw(&handle), HANDLE_FLAG_INHERIT.0, Default::default()) }
            .map_err(failed("preparing a pipe"))?;
        Ok(File::from(handle))
    }

    /// Quotes as the C runtime of the child expects. `cmd` reads its line in its own way.
    fn command_line(program: &Path, args: &[String]) -> Vec<u16> {
        let mut line = program.to_string_lossy().to_string();
        let is_cmd = line.eq_ignore_ascii_case("cmd.exe");
        for (i, arg) in args.iter().enumerate() {
            line.push(' ');
            if is_cmd && i == 1 {
                // `/S /C "..."` keeps everything between the outer quotes as it is.
                line = format!("cmd.exe /S /C \"{arg}\"");
            } else if arg.is_empty() || arg.contains([' ', '\t', '"', '\n']) {
                line.push('"');
                let mut slashes = 0;
                for c in arg.chars() {
                    match c {
                        '\\' => slashes += 1,
                        '"' => {
                            line.push_str(&"\\".repeat(slashes + 1));
                            slashes = 0;
                        }
                        _ => slashes = 0,
                    }
                    line.push(c);
                }
                line.push_str(&"\\".repeat(slashes));
                line.push('"');
            } else {
                line.push_str(arg);
            }
        }
        line.encode_utf16().chain([0]).collect()
    }

    fn environment() -> Vec<u16> {
        let (set, remove) = env_changes();
        let same = |a: &OsStr, b: &str| a.to_string_lossy().eq_ignore_ascii_case(b);
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                !remove.iter().any(|r| same(k, r)) && !set.iter().any(|(s, _)| same(k, s))
            })
            .collect();
        vars.extend(set.iter().map(|(k, v)| (k.into(), v.into())));
        vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
        let mut block = Vec::new();
        for (k, v) in vars {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    fn job_object() -> Result<OwnedHandle> {
        let job = owned(
            unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(failed("creating a job"))?,
        );
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        }
        .map_err(failed("limiting a job"))?;
        Ok(job)
    }

    impl Running {
        pub fn spawn(
            program: &Path,
            args: &[String],
            cwd: &Path,
            terminal: bool,
        ) -> Result<(Self, Pipes, Input)> {
            let job = job_object()?;
            let (in_read, in_write) = pipe()?;
            let (out_read, out_write) = pipe()?;
            let mut console = None;
            // Only these reach the child, whatever else is being started at the same time.
            let handles = [raw(&in_read), raw(&out_write)];
            if terminal {
                let size = COORD { X: 120, Y: 40 };
                console = Some(
                    unsafe { CreatePseudoConsole(size, handles[0], handles[1], 0) }
                        .map_err(failed("opening a terminal"))?,
                );
            }

            let mut size = 0;
            let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
            let mut room = vec![0usize; size.div_ceil(size_of::<usize>())];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(room.as_mut_ptr().cast());
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = list;
            // Without this the child would take our own standard handles, terminal or not.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            if !terminal {
                startup.StartupInfo.hStdInput = handles[0];
                startup.StartupInfo.hStdOutput = handles[1];
                startup.StartupInfo.hStdError = handles[1];
            }
            let mut line = command_line(program, args);
            let env = environment();
            let dir: Vec<u16> = cwd.as_os_str().encode_wide().chain([0]).collect();
            let mut info = PROCESS_INFORMATION::default();
            let mut flags =
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
            if !terminal {
                flags |= CREATE_NO_WINDOW;
            }
            let created = unsafe {
                InitializeProcThreadAttributeList(Some(list), 1, None, &mut size).and_then(|()| {
                    let updated = match &console {
                        Some(console) => UpdateProcThreadAttribute(
                            list,
                            0,
                            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                            Some(console.0 as *const _),
                            size_of::<HPCON>(),
                            None,
                            None,
                        ),
                        None => UpdateProcThreadAttribute(
                            list,
                            0,
                            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                            Some(handles.as_ptr().cast()),
                            size_of_val(&handles),
                            None,
                            None,
                        ),
                    };
                    let created = updated.and_then(|()| {
                        CreateProcessW(
                            PCWSTR::null(),
                            Some(PWSTR(line.as_mut_ptr())),
                            None,
                            None,
                            !terminal,
                            flags,
                            Some(env.as_ptr().cast()),
                            PCWSTR(dir.as_ptr()),
                            &startup.StartupInfo,
                            &mut info,
                        )
                    });
                    DeleteProcThreadAttributeList(list);
                    created
                })
            };
            if let Err(e) = created {
                if let Some(console) = console {
                    unsafe { ClosePseudoConsole(console) };
                }
                return Err(ExoError::InvalidInput(format!(
                    "could not start '{}': {e}",
                    program.display()
                )));
            }
            let main_thread = owned(info.hThread);
            let mut running = Self {
                process: owned(info.hProcess),
                job,
                console,
            };
            // It enters the job before it runs, so nothing it starts can escape.
            if let Err(e) =
                unsafe { AssignProcessToJobObject(raw(&running.job), raw(&running.process)) }
            {
                use windows::Win32::System::Threading::TerminateProcess;
                let _ = unsafe { TerminateProcess(raw(&running.process), 1) };
                running.close_console();
                return Err(failed("containing the process")(e));
            }
            unsafe { ResumeThread(raw(&main_thread)) };
            Ok((
                running,
                vec![Box::new(keep(out_read)?)],
                Box::new(keep(in_write)?),
            ))
        }

        pub fn exit_code(&mut self) -> Option<i32> {
            let mut code = 0u32;
            unsafe {
                if WaitForSingleObject(raw(&self.process), 0).0 != 0 {
                    return None;
                }
                GetExitCodeProcess(raw(&self.process), &mut code).ok();
            }
            Some(code as i32)
        }

        pub fn close_console(&mut self) {
            if let Some(console) = self.console.take() {
                unsafe { ClosePseudoConsole(console) };
            }
        }

        pub fn kill(&mut self) {
            let _ = unsafe { TerminateJobObject(raw(&self.job), 1) };
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.kill();
            self.close_console();
        }
    }
}
