//! Which CPUs the per-core runner uses, and pinning threads to them.

use std::io;

use crate::server::error::GmfError;

/// Which CPUs to serve on. The selection always stays inside the process's
/// CPU affinity mask (for example a cgroup cpuset or `taskset`), so it never
/// pins to a CPU the process is not allowed to use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Cores {
    /// Every CPU in the affinity mask, one core per logical CPU. The default.
    #[default]
    Allowed,
    /// The first `n` CPUs of the affinity mask.
    Count(usize),
    /// Exactly these CPU ids. Each must be in the affinity mask.
    List(Vec<usize>),
}

/// One serving core: its position among the server's cores and the CPU it runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CoreId {
    index: usize,
    cpu: usize,
}

impl CoreId {
    pub(crate) fn new(index: usize, cpu: usize) -> Self {
        Self { index, cpu }
    }

    /// Position of this core, from `0` to the number of cores minus one.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Operating-system id of the CPU this core runs on.
    #[must_use]
    pub fn cpu(&self) -> usize {
        self.cpu
    }
}

/// Resolve `spec` against the CPUs the process may use.
pub(crate) fn select(spec: &Cores, allowed: &[usize]) -> Result<Vec<usize>, GmfError> {
    if allowed.is_empty() {
        return Err(GmfError::InvalidConfig(
            "the process affinity mask contains no CPUs".into(),
        ));
    }
    match spec {
        Cores::Allowed => Ok(allowed.to_vec()),
        Cores::Count(0) => Err(GmfError::InvalidConfig(
            "Cores::Count must be at least 1".into(),
        )),
        Cores::Count(n) if *n > allowed.len() => Err(GmfError::InvalidConfig(format!(
            "Cores::Count({n}) but the process may only use {} CPUs: {allowed:?}",
            allowed.len()
        ))),
        Cores::Count(n) => Ok(allowed[..*n].to_vec()),
        Cores::List(cpus) => {
            if cpus.is_empty() {
                return Err(GmfError::InvalidConfig("Cores::List is empty".into()));
            }
            for (i, cpu) in cpus.iter().enumerate() {
                if !allowed.contains(cpu) {
                    return Err(GmfError::InvalidConfig(format!(
                        "CPU {cpu} is not in the process affinity mask {allowed:?}"
                    )));
                }
                if cpus[..i].contains(cpu) {
                    return Err(GmfError::InvalidConfig(format!(
                        "CPU {cpu} is listed twice"
                    )));
                }
            }
            Ok(cpus.clone())
        }
    }
}

/// CPUs this process may run on, in ascending order.
#[cfg(target_os = "linux")]
pub(crate) fn allowed_cpus() -> io::Result<Vec<usize>> {
    // SAFETY: cpu_set_t is plain data, so all-zero is a valid empty set, and
    // sched_getaffinity writes at most size_of::<cpu_set_t>() bytes into it.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let rc =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((0..libc::CPU_SETSIZE as usize)
        // SAFETY: `cpu` is below CPU_SETSIZE, the capacity of `set`.
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
        .collect())
}

/// CPUs this process may run on. Without an affinity API, every CPU counts.
#[cfg(not(target_os = "linux"))]
pub(crate) fn allowed_cpus() -> io::Result<Vec<usize>> {
    Ok((0..std::thread::available_parallelism()?.get()).collect())
}

/// Restrict the calling thread to `cpu`.
#[cfg(target_os = "linux")]
pub(crate) fn pin_current_thread(cpu: usize) -> io::Result<()> {
    // SAFETY: as above; CPU_SET writes inside `set` only (callers pass CPUs from
    // the affinity mask, which are below CPU_SETSIZE), and sched_setaffinity
    // reads exactly size_of::<cpu_set_t>() bytes from it.
    let rc = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Pinning is not available on this platform; threads run unpinned.
#[cfg(not(target_os = "linux"))]
pub(crate) fn pin_current_thread(_cpu: usize) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid(result: Result<Vec<usize>, GmfError>) -> String {
        match result {
            Err(GmfError::InvalidConfig(msg)) => msg,
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    #[test]
    fn allowed_uses_the_whole_mask() {
        assert_eq!(
            select(&Cores::Allowed, &[4, 5, 6, 7]).ok(),
            Some(vec![4, 5, 6, 7])
        );
    }

    #[test]
    fn count_takes_the_first_allowed_cpus_not_zero_to_n() {
        assert_eq!(
            select(&Cores::Count(2), &[12, 13, 14, 15]).ok(),
            Some(vec![12, 13])
        );
    }

    #[test]
    fn count_rejects_zero_and_more_than_allowed() {
        invalid(select(&Cores::Count(0), &[0, 1]));
        assert!(invalid(select(&Cores::Count(3), &[0, 1])).contains("may only use 2 CPUs"));
    }

    #[test]
    fn list_must_be_inside_the_mask_without_duplicates() {
        assert_eq!(
            select(&Cores::List(vec![14, 12]), &[12, 13, 14]).ok(),
            Some(vec![14, 12])
        );
        assert!(invalid(select(&Cores::List(vec![0]), &[12, 13]))
            .contains("not in the process affinity mask"));
        assert!(invalid(select(&Cores::List(vec![12, 12]), &[12, 13])).contains("listed twice"));
        invalid(select(&Cores::List(vec![]), &[12]));
    }

    #[test]
    fn an_empty_mask_is_an_error() {
        invalid(select(&Cores::Allowed, &[]));
    }

    #[test]
    fn this_process_has_at_least_one_allowed_cpu() {
        assert!(!allowed_cpus().expect("read the affinity mask").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pinning_leaves_exactly_that_cpu_in_the_threads_mask() {
        let cpu = *allowed_cpus()
            .expect("read the affinity mask")
            .last()
            .expect("at least one CPU");
        let mask = std::thread::spawn(move || {
            pin_current_thread(cpu).expect("pin");
            allowed_cpus().expect("read the affinity mask")
        })
        .join()
        .expect("thread");
        assert_eq!(mask, vec![cpu]);
    }
}
