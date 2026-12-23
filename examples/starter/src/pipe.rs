//! Duplex client for the local Wisp pipe. Overlapped I/O lets a blocked reader
//! coexist with replies and notifications written through the same file.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::sync::Arc;
use windows::Win32::{
    Foundation::{ERROR_BROKEN_PIPE, ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{FILE_FLAG_OVERLAPPED, ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects},
    },
};
use windows::core::{HRESULT, Owned};

pub struct Pipe {
    file: File,
    completion: Owned<HANDLE>,
    stop: Arc<Signal>,
}

struct Signal(Owned<HANDLE>);

// SAFETY: the shared event stays owned for every read, write and signal operation.
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

pub struct Reader {
    file: File,
    stop: Arc<Signal>,
}

impl Reader {
    pub fn open(self) -> io::Result<Pipe> {
        Pipe::endpoint(self.file, self.stop)
    }
}

impl Pipe {
    pub fn open(path: &OsStr) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(0x0011_0000) // SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .open(path)?;
        let stop = Arc::new(Signal(event()?));
        Self::endpoint(file, stop)
    }

    fn endpoint(file: File, stop: Arc<Signal>) -> io::Result<Self> {
        Ok(Self {
            file,
            completion: event()?,
            stop,
        })
    }

    pub fn reader(&self) -> io::Result<Reader> {
        Ok(Reader {
            file: self.file.try_clone()?,
            stop: self.stop.clone(),
        })
    }

    pub fn stop(&self) {
        unsafe {
            let _ = SetEvent(*self.stop.0);
        }
    }

    fn transfer(
        &mut self,
        timeout: u32,
        start: impl FnOnce(HANDLE, &mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let file = HANDLE(self.file.as_raw_handle());
        let mut operation = OVERLAPPED {
            hEvent: *self.completion,
            ..Default::default()
        };
        unsafe {
            ResetEvent(*self.completion)?;
            if let Err(error) = start(file, &mut operation) {
                if error.code() != HRESULT::from_win32(ERROR_IO_PENDING.0) {
                    return Err(error.into());
                }
                let wait =
                    WaitForMultipleObjects(&[*self.completion, *self.stop.0], false, timeout);
                if wait != WAIT_OBJECT_0 {
                    let failure = if wait == WAIT_TIMEOUT {
                        io::ErrorKind::TimedOut.into()
                    } else if wait.0 == WAIT_OBJECT_0.0 + 1 {
                        io::ErrorKind::BrokenPipe.into()
                    } else {
                        io::Error::last_os_error()
                    };
                    let _ = CancelIoEx(file, Some(&operation));
                    let _ = GetOverlappedResult(file, &operation, &mut 0, true);
                    return Err(failure);
                }
            }
            let mut transferred = 0;
            GetOverlappedResult(file, &operation, &mut transferred, true)?;
            Ok(transferred as usize)
        }
    }
}

fn event() -> io::Result<Owned<HANDLE>> {
    Ok(unsafe { Owned::new(CreateEventW(None, true, false, None)?) })
}

impl io::Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.transfer(INFINITE, |file, operation| unsafe {
            ReadFile(file, Some(buffer), None, Some(operation))
        }) {
            Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE.0 as i32) => Ok(0),
            result => result,
        }
    }
}

impl io::Write for Pipe {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.transfer(2_000, |file, operation| unsafe {
            WriteFile(file, Some(buffer), None, Some(operation))
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
