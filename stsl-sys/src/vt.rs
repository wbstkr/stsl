mod sys {
    #![allow(non_camel_case_types)]

    // Frozen Linux ABI values from <linux/vt.h>
    pub const VT_OPENQRY: libc::Ioctl = 0x5600;
    pub const VT_GETSTATE: libc::Ioctl = 0x5603;
    pub const VT_ACTIVATE: libc::Ioctl = 0x5606;
    pub const VT_WAITACTIVE: libc::Ioctl = 0x5607;
    pub const VT_DISALLOCATE: libc::Ioctl = 0x5608;
    pub const VT_LOCKSWITCH: libc::Ioctl = 0x560B;
    pub const VT_UNLOCKSWITCH: libc::Ioctl = 0x560C;

    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub struct vt_stat {
        pub v_active: libc::c_ushort,
        pub v_signal: libc::c_ushort,
        pub v_state: libc::c_ushort,
    }
}

use std::fs::File;
use std::marker::PhantomData;
use std::os::unix::io::RawFd;

pub fn set_controlling_tty(fd: RawFd) -> std::io::Result<()> {
    let ret = unsafe {
        libc::setsid();
        libc::ioctl(fd, libc::TIOCSCTTY, 0)
    };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Debug)]
pub struct Console {
    inner: Inner,
}

#[derive(Debug)]
pub struct Inner {
    f: File,
}

impl Inner {
    pub fn acquire() -> std::io::Result<Self> {
        let mut last_err = None;
        for path in ["/dev/tty0", "/dev/console"] {
            match File::open(path) {
                Ok(f) => {
                    let candidate = Self { f };
                    // Verify this fd actually supports VT ioctls (e.g. skip redirected /dev/console).
                    let mut s = sys::vt_stat::default();
                    let ret = unsafe {
                        libc::ioctl(
                            candidate.fd(),
                            sys::VT_GETSTATE,
                            &mut s as *mut sys::vt_stat,
                        )
                    };
                    if ret != -1 {
                        return Ok(candidate);
                    }
                    last_err = Some(std::io::Error::new(
                        std::io::Error::last_os_error().kind(),
                        format!("{path} VT_GETSTATE failed: {}", std::io::Error::last_os_error()),
                    ));
                }
                Err(err) => {
                    last_err = Some(std::io::Error::new(
                        err.kind(),
                        format!("open {path}: {err}"),
                    ));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("no VT console device available")))
    }

    pub fn fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.f.as_raw_fd()
    }
}

impl Console {
    pub fn acquire() -> std::io::Result<Self> {
        Inner::acquire().map(|inner| Self { inner })
    }

    pub fn current_vt(&self) -> Vt<'_> {
        self.inner.get_current_vt()
    }

    pub fn new_vt(&self) -> Vt<'_> {
        self.inner.get_next_vt(self)
    }

    pub fn try_new_vt(&self) -> std::io::Result<Vt<'_>> {
        self.inner.try_get_next_vt(self)
    }

    /// Allocate a free VT numbered at least `min_vt` (up to 15, avoiding systemd-logind's
    /// `autovt@ttyN` range so `getty@ttyN.service` does not race for the VT). Falls back to
    /// `VT_OPENQRY` if `VT_GETSTATE` fails or no higher VT in `min_vt..=15` is free.
    pub fn try_new_vt_above(&self, min_vt: i32) -> std::io::Result<Vt<'_>> {
        self.inner.try_get_next_vt_above(self, min_vt)
    }

    pub fn lock_switch(&self) -> VtLockGuard<'_> {
        VtLockGuard::acquire(self)
    }

    pub fn on_vt<T>(&self, target: &Vt, action: impl Fn() -> T) -> T {
        let current = self.current_vt();
        let _guard = VtSwitchGuard::acquire(self, &current, target);

        action()
    }

    pub fn on_vt_locked<T>(&self, target: &Vt, action: impl Fn() -> T) -> T {
        self.on_vt(target, || {
            let _lock = self.lock_switch();
            action()
        })
    }

    /// Switch to `target`, wait for it to become active, and engage `VT_LOCKSWITCH`, failing
    /// loudly instead of running `action` unlocked if any VT ioctl fails.
    pub fn try_on_vt_locked<T>(
        &self,
        target: &Vt,
        action: impl Fn() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let current = self.current_vt();
        let _switch = VtSwitchGuard::try_acquire(self, &current, target)?;
        let _lock = VtLockGuard::try_acquire(self)?;
        action()
    }
}

pub struct VtLockGuard<'c> {
    console: &'c Console,
}

impl<'c> VtLockGuard<'c> {
    fn acquire(console: &'c Console) -> Self {
        console.inner.lockswitch();
        Self { console }
    }

    fn try_acquire(console: &'c Console) -> std::io::Result<Self> {
        console.inner.try_lockswitch().map_err(|err| {
            std::io::Error::new(err.kind(), format!("VT_LOCKSWITCH failed: {err}"))
        })?;
        Ok(Self { console })
    }
}

impl<'c> Drop for VtLockGuard<'c> {
    fn drop(&mut self) {
        self.console.inner.unlockswitch();
    }
}

pub struct VtSwitchGuard<'c, 'vt> {
    console: &'c Console,
    from: &'vt Vt<'c>,
}

impl<'c, 'vt> VtSwitchGuard<'c, 'vt> {
    fn acquire(console: &'c Console, from: &'vt Vt<'c>, to: &'vt Vt<'c>) -> Self {
        console.inner.activate(to);
        console.inner.wait_active(to);

        Self { console, from }
    }

    fn try_acquire(
        console: &'c Console,
        from: &'vt Vt<'c>,
        to: &'vt Vt<'c>,
    ) -> std::io::Result<Self> {
        console.inner.try_activate(to).map_err(|err| {
            std::io::Error::new(err.kind(), format!("VT_ACTIVATE({}) failed: {err}", to.number()))
        })?;
        let guard = Self { console, from };
        console.inner.try_wait_active(to).map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("VT_WAITACTIVE({}) failed: {err}", to.number()),
            )
        })?;
        Ok(guard)
    }
}

impl<'c, 'vt> Drop for VtSwitchGuard<'c, 'vt> {
    fn drop(&mut self) {
        self.console.inner.activate(self.from);
        self.console.inner.wait_active(self.from)
    }
}

trait IoctlConsole {
    fn get_current_vt(&self) -> Vt<'_>;
    fn get_next_vt<'c>(&self, console: &'c Console) -> Vt<'c>;
    fn try_get_next_vt<'c>(&self, console: &'c Console) -> std::io::Result<Vt<'c>>;
    fn try_get_next_vt_above<'c>(&self, console: &'c Console, min_vt: i32) -> std::io::Result<Vt<'c>>;
    fn activate(&self, vt: &Vt);
    fn try_activate(&self, vt: &Vt) -> std::io::Result<()>;
    fn wait_active(&self, vt: &Vt);
    fn try_wait_active(&self, vt: &Vt) -> std::io::Result<()>;
    fn lockswitch(&self);
    fn try_lockswitch(&self) -> std::io::Result<()>;
    fn unlockswitch(&self);
    unsafe fn disallocate(&self, vt: &Vt);
}

impl IoctlConsole for Inner {
    fn get_current_vt(&self) -> Vt<'_> {
        use std::convert::TryInto;

        let mut s = sys::vt_stat::default();
        unsafe {
            libc::ioctl(self.fd(), sys::VT_GETSTATE, &mut s as *mut sys::vt_stat);
        }
        Vt::with_number(VtNumber(s.v_active.try_into().unwrap()))
    }

    fn get_next_vt<'c>(&self, console: &'c Console) -> Vt<'c> {
        self.try_get_next_vt(console)
            .expect("Failed to allocate a free VT via VT_OPENQRY")
    }

    fn try_get_next_vt<'c>(&self, console: &'c Console) -> std::io::Result<Vt<'c>> {
        let mut n: libc::c_int = 0;
        let ret = unsafe { libc::ioctl(self.fd(), sys::VT_OPENQRY, &mut n as *mut libc::c_int) };
        if ret == -1 {
            return Err(std::io::Error::last_os_error());
        }
        if n <= 0 {
            return Err(std::io::Error::other(format!(
                "VT_OPENQRY returned invalid VT number: {n}"
            )));
        }

        Ok(Vt::allocate_with_number(console, VtNumber(n)))
    }

    fn try_get_next_vt_above<'c>(
        &self,
        console: &'c Console,
        min_vt: i32,
    ) -> std::io::Result<Vt<'c>> {
        let mut s = sys::vt_stat::default();
        let ret = unsafe { libc::ioctl(self.fd(), sys::VT_GETSTATE, &mut s as *mut sys::vt_stat) };
        if ret != -1
            && let Some(n) = first_free_vt_in_state(s.v_state, min_vt)
        {
            return Ok(Vt::allocate_with_number(console, VtNumber(n)));
        }
        self.try_get_next_vt(console)
    }

    fn activate(&self, vt: &Vt) {
        let _ = self.try_activate(vt);
    }

    fn try_activate(&self, vt: &Vt) -> std::io::Result<()> {
        let n: libc::c_int = vt.number.0;
        let ret = unsafe { libc::ioctl(self.fd(), sys::VT_ACTIVATE, n) };
        if ret == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn wait_active(&self, vt: &Vt) {
        let _ = self.try_wait_active(vt);
    }

    fn try_wait_active(&self, vt: &Vt) -> std::io::Result<()> {
        let n: libc::c_int = vt.number.0;
        loop {
            let ret = unsafe { libc::ioctl(self.fd(), sys::VT_WAITACTIVE, n) };
            if ret != -1 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn lockswitch(&self) {
        let _ = self.try_lockswitch();
    }

    fn try_lockswitch(&self) -> std::io::Result<()> {
        let ret = unsafe { libc::ioctl(self.fd(), sys::VT_LOCKSWITCH, 1) };
        if ret == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn unlockswitch(&self) {
        unsafe {
            libc::ioctl(self.fd(), sys::VT_UNLOCKSWITCH, 1);
        }
    }

    unsafe fn disallocate(&self, vt: &Vt) {
        let n: libc::c_int = vt.number.0;
        unsafe {
            libc::ioctl(self.fd(), sys::VT_DISALLOCATE, n);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VtNumber(i32);

#[derive(Debug)]
pub struct Vt<'c> {
    number: VtNumber,
    allocated_by: Option<&'c Console>,
}

impl<'c> Vt<'c> {
    pub fn allocate_with_number(console: &'c Console, number: VtNumber) -> Self {
        Self {
            number,
            allocated_by: Some(console),
        }
    }

    pub fn with_number(number: VtNumber) -> Self {
        Self {
            number,
            allocated_by: None,
        }
    }

    pub fn number(&self) -> i32 {
        self.number.0
    }

    pub fn stream(&self) -> std::io::Result<VtStream<'_>> {
        VtStream::from_vt(self)
    }
}

impl<'c> Drop for Vt<'c> {
    fn drop(&mut self) {
        if let Some(console) = self.allocated_by {
            unsafe {
                console.inner.disallocate(self);
            }
        }
    }
}

#[derive(Debug)]
pub struct VtStream<'vt> {
    file: std::fs::File,
    _vt: PhantomData<&'vt ()>,
}

impl<'vt> VtStream<'vt> {
    pub fn with_file(file: File) -> Self {
        Self {
            file,
            _vt: PhantomData,
        }
    }

    pub fn from_vt(vt: &'vt Vt) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;

        let path = format!("/dev/tty{}", vt.number.0);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&path)
            .map_err(|err| std::io::Error::new(err.kind(), format!("open {path}: {err}")))?;

        Ok(Self::with_file(file))
    }

    pub fn chown(&self, uid: u32, gid: u32) -> std::io::Result<()> {
        use std::os::unix::io::AsRawFd;
        let ret = unsafe { libc::fchown(self.file.as_raw_fd(), uid, gid) };
        if ret == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn first_free_vt_in_state(v_state: u16, min_vt: i32) -> Option<i32> {
    let start = min_vt.max(1);
    (start..=15).find(|&vt| (v_state & (1u16 << vt)) == 0)
}

impl<'vt> std::os::unix::io::AsRawFd for VtStream<'vt> {
    fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::first_free_vt_in_state;

    #[test]
    fn skips_lower_and_allocated_vts() {
        // Bit 0 is unused/reserved; bits 1, 2, 7 allocated.
        let state = (1u16 << 1) | (1u16 << 2) | (1u16 << 7);
        assert_eq!(first_free_vt_in_state(state, 7), Some(8));
        assert_eq!(first_free_vt_in_state(state, 8), Some(8));
        assert_eq!(first_free_vt_in_state(state, 1), Some(3));
    }

    #[test]
    fn returns_none_when_high_vts_full() {
        let state = 0xFF80u16; // bits 7..=15 all set
        assert_eq!(first_free_vt_in_state(state, 7), None);
    }
}
