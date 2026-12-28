/// Set the calling thread's CPU affinity immediately, for example before
/// entering a compiled graph. For a [`Runner`](crate::interp::Runner), use
/// [`pin_to_cores`](crate::interp::Runner::pin_to_cores) to do this at run time.
///
/// On Linux, pass logical CPU IDs. The kernel intersects the requested set
/// with online CPUs and cpuset restrictions. An empty intersection or an
/// index outside `cpu_set_t` is an error. The mask persists until changed
/// and threads spawned afterwards inherit it. Start workers that need the
/// original mask before calling this function. Pinning does not reserve a
/// CPU for this thread. See Linux's `isolcpus` for CPU isolation.
///
/// An empty slice leaves the mask unchanged. On other platforms every call
/// is a no-op.
pub fn pin_current_thread(cores: &[usize]) -> anyhow::Result<()> {
    if cores.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        use anyhow::Context;

        validate_cores(cores)?;
        // SAFETY: an all-zero cpu_set_t is an empty mask. Every index was
        // checked above and the mask lives for the entire syscall. PID 0
        // selects the calling thread.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for &core in cores {
                libc::CPU_SET(core, &mut set);
            }
            if libc::sched_setaffinity(0, size_of_val(&set), &set) != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("pinning the current thread to cores {cores:?}"));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn validate_cores(cores: &[usize]) -> anyhow::Result<()> {
    let max = libc::CPU_SETSIZE as usize;
    if let Some(&bad) = cores.iter().find(|&&core| core >= max) {
        anyhow::bail!("core {bad} is out of range (CPU_SETSIZE = {max})");
    }
    Ok(())
}
