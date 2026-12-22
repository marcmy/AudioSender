//! Priority for threads that must run on time. They sleep nearly always, so this does not take
//! processor time from a game; it only lets them start promptly.

/// Raises the current thread's priority until the returned value is dropped.
pub use imp::{raise_priority, Priority};

#[cfg(windows)]
mod imp {
    use windows::core::w;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    };

    pub struct Priority(Option<HANDLE>);

    pub fn raise_priority() -> Priority {
        let mut index = 0;
        Priority(unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }.ok())
    }

    impl Drop for Priority {
        fn drop(&mut self) {
            if let Some(handle) = self.0 {
                let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub struct Priority;

    pub fn raise_priority() -> Priority {
        let class = libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE;
        unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
        Priority
    }
}

/// Elsewhere this needs privileges that a desktop program normally lacks.
#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    pub struct Priority;

    pub fn raise_priority() -> Priority {
        Priority
    }
}
