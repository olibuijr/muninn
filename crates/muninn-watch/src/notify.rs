//! Directory change notification through the inotify syscalls (Linux, via libc; no extra crate).
//! Elsewhere Inotify::new returns None and muninn-watch polls.
use std::path::Path;
use std::time::Duration;

const IN_Q_OVERFLOW: u32 = 0x0000_4000;
const IN_IGNORED: u32 = 0x0000_8000;
/// Size of struct inotify_event without its name.
const HEADER: usize = 16;

/// Parses a read() buffer of inotify events: the watch descriptors that saw a change (in order,
/// deduplicated) and whether the kernel queue overflowed (some events were lost).
pub fn parse_events(buf: &[u8]) -> (Vec<i32>, bool) {
    let mut wds = Vec::new();
    let mut overflow = false;
    let mut o = 0;
    while o + HEADER <= buf.len() {
        let word = |i: usize| -> [u8; 4] { buf[o + i..o + i + 4].try_into().unwrap_or([0; 4]) };
        let wd = i32::from_ne_bytes(word(0));
        let mask = u32::from_ne_bytes(word(4));
        let len = u32::from_ne_bytes(word(12)) as usize;
        if mask & IN_Q_OVERFLOW != 0 {
            overflow = true;
        } else if mask & IN_IGNORED == 0 && wd >= 0 && !wds.contains(&wd) {
            wds.push(wd);
        }
        o += HEADER + len;
    }
    (wds, overflow)
}

#[cfg(target_os = "linux")]
pub struct Inotify {
    fd: i32,
}

#[cfg(target_os = "linux")]
impl Inotify {
    const MASK: u32 = libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_ONLYDIR
        | libc::IN_EXCL_UNLINK;

    pub fn new() -> Option<Self> {
        // SAFETY: inotify_init1 takes only flags and returns a new descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        (fd >= 0).then_some(Self { fd })
    }

    /// Watches one directory (not recursive); returns its watch descriptor.
    pub fn add(&self, dir: &Path) -> std::io::Result<i32> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: fd is our inotify descriptor and c a valid NUL-terminated path for the call.
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), Self::MASK) };
        if wd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(wd)
        }
    }

    pub fn remove(&self, wd: i32) {
        // SAFETY: removing an unknown descriptor only returns EINVAL.
        unsafe {
            libc::inotify_rm_watch(self.fd, wd);
        }
    }

    /// Waits up to timeout for events and drains them: (watch descriptors, overflowed).
    pub fn wait(&self, timeout: Duration) -> (Vec<i32>, bool) {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd for the duration of the call.
        let n = unsafe { libc::poll(&mut pfd, 1, ms) };
        if n <= 0 {
            return (Vec::new(), false);
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut wds: Vec<i32> = Vec::new();
        let mut overflow = false;
        loop {
            // SAFETY: buf is writable for buf.len() bytes; the descriptor is non-blocking.
            let r = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if r <= 0 {
                break;
            }
            let (w, o) = parse_events(&buf[..r as usize]);
            overflow |= o;
            for x in w {
                if !wds.contains(&x) {
                    wds.push(x);
                }
            }
        }
        (wds, overflow)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Inotify {
    fn drop(&mut self) {
        // SAFETY: we own fd and close it once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// Not Linux: no notification, the watcher polls.
#[cfg(not(target_os = "linux"))]
pub struct Inotify;

#[cfg(not(target_os = "linux"))]
impl Inotify {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn add(&self, _dir: &Path) -> std::io::Result<i32> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    pub fn remove(&self, _wd: i32) {}
    pub fn wait(&self, timeout: Duration) -> (Vec<i32>, bool) {
        std::thread::sleep(timeout);
        (Vec::new(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(wd.to_ne_bytes());
        v.extend(mask.to_ne_bytes());
        v.extend(0u32.to_ne_bytes());
        v.extend((name.len() as u32).to_ne_bytes());
        v.extend(name);
        v
    }

    #[test]
    fn parses_event_records() {
        let mut b = ev(3, 0x2, b"a.rs\0\0\0\0");
        b.extend(ev(5, 0x100, b""));
        b.extend(ev(3, 0x8, b"b.rs\0\0\0\0"));
        b.extend(ev(7, IN_IGNORED, b""));
        assert_eq!(parse_events(&b), (vec![3, 5], false));
        assert_eq!(parse_events(&ev(-1, IN_Q_OVERFLOW, b"")), (vec![], true));
        assert_eq!(parse_events(&b[..10]), (vec![], false));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sees_a_file_written_in_a_watched_dir() {
        let d = std::env::temp_dir().join(format!("muninn-watch-ino-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ino = Inotify::new().expect("inotify");
        let wd = ino.add(&d).unwrap();
        assert_eq!(ino.wait(Duration::from_millis(10)), (vec![], false));
        std::fs::write(d.join("x.txt"), "hi").unwrap();
        assert_eq!(ino.wait(Duration::from_secs(2)).0, vec![wd]);
        ino.remove(wd);
        let _ = std::fs::remove_dir_all(&d);
    }
}
