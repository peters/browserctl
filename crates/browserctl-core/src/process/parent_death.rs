//! Parent-death watchdog for Unix browser and `WebDriver` process groups.
//!
//! Each spawned browser or service starts in its own process group, and one
//! small `/bin/sh` watchdog is spawned into that same group with a piped
//! standard input held open by the launcher. Keeping the watchdog inside the
//! group prevents group-ID reuse while it is alive and lets normal group kills
//! stop it alongside the browser; the launcher always kills and reaps the
//! watchdog on teardown so no zombie accumulates, while any unexpected death
//! of the launcher closes the pipe and triggers `kill -KILL 0` on the group.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

const WATCHDOG_SCRIPT: &str = "while IFS= read -r _; do :; done; kill -KILL 0";

pub(super) struct ParentDeathWatchdog {
    child: Child,
    pipe: Option<ChildStdin>,
}

impl ParentDeathWatchdog {
    pub(super) fn arm(process_group: u32) -> io::Result<Self> {
        let pgid = i32::try_from(process_group).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("process group id {process_group} out of range: {error}"),
            )
        })?;
        if pgid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid process group id {process_group}"),
            ));
        }

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", WATCHDOG_SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(pgid);
        let mut child = command.spawn()?;
        let Some(pipe) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("parent-death watchdog stdin was unavailable"));
        };
        Ok(Self {
            child,
            pipe: Some(pipe),
        })
    }

    pub(super) fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.pipe = None;
    }

    #[cfg(test)]
    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    #[cfg(test)]
    pub(super) fn close_pipe_for_test(&mut self) {
        self.pipe = None;
    }

    #[cfg(test)]
    pub(super) fn try_wait_for_test(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for ParentDeathWatchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::super::{ProcessChild, kill_and_reap, spawn_process};
    use super::*;

    const SIGKILL_HELPER_DIR_ENV: &str = "BROWSERCTL_WATCHDOG_HELPER_DIR";
    const SIGKILL_HELPER_TEST_NAME: &str = "process::parent_death::tests::sigkill_launcher_helper";
    const STANDIN_SCRIPT: &str = "sleep 60 & p1=$!; sleep 60 & p2=$!; printf '%s\\n%s\\n' \"$p1\" \"$p2\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait";

    struct ProcessCleanupGuard {
        process_groups: Vec<u32>,
        exact_pids: Vec<u32>,
    }

    impl ProcessCleanupGuard {
        fn new() -> Self {
            Self {
                process_groups: Vec::new(),
                exact_pids: Vec::new(),
            }
        }

        fn track_group(&mut self, pgid: u32) {
            self.process_groups.push(pgid);
        }

        fn track_pid(&mut self, pid: u32) {
            self.exact_pids.push(pid);
        }

        fn disarm(&mut self) {
            self.process_groups.clear();
            self.exact_pids.clear();
        }
    }

    impl Drop for ProcessCleanupGuard {
        fn drop(&mut self) {
            for &pgid in &self.process_groups {
                let group = format!("-{pgid}");
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", group.as_str()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            for &pid in &self.exact_pids {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn new(child: Child) -> Self {
            Self(Some(child))
        }

        fn id(&self) -> u32 {
            self.0.as_ref().map_or(0, Child::id)
        }

        fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            match self.0.as_mut() {
                Some(child) => child.try_wait(),
                None => Ok(None),
            }
        }

        fn wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            match self.0.take() {
                Some(mut child) => child.wait().map(Some),
                None => Ok(None),
            }
        }

        fn kill_and_wait(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    fn spawn_standin_tree(pid_file: &Path) -> ProcessChild {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                STANDIN_SCRIPT,
                "browserctl-watchdog-standin",
                &pid_file.display().to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        spawn_process(command).unwrap_or_else(|error| panic!("spawn stand-in tree: {error}"))
    }

    fn read_complete_pid_list(path: &Path, expected_count: usize) -> Option<Vec<u32>> {
        let contents = std::fs::read_to_string(path).ok()?;
        let pids: Vec<u32> = contents
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .filter(|&pid| pid > 0)
            .collect();
        (pids.len() == expected_count).then_some(pids)
    }

    fn wait_for_pid_list(path: &Path, expected_count: usize, timeout: Duration) -> Vec<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pids) = read_complete_pid_list(path, expected_count) {
                return pids;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected_count} PIDs in {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_helper_pid_list(
        helper: &mut ChildGuard,
        path: &Path,
        expected_count: usize,
        timeout: Duration,
    ) -> Vec<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pids) = read_complete_pid_list(path, expected_count) {
                return pids;
            }
            if let Ok(Some(status)) = helper.try_wait() {
                panic!(
                    "sigkill helper exited early ({status}) before writing {}",
                    path.display()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected_count} PIDs in {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn process_is_alive(pid: u32) -> bool {
        Command::new("/bin/kill")
            .args(["-0", "--", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn wait_until_all_gone(pids: &[u32], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if pids.iter().all(|&pid| !process_is_alive(pid)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn watchdog_kills_the_process_group_when_the_launcher_pipe_closes() {
        let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let pid_file = dir.path().join("standin.pids");
        let mut guard = ProcessCleanupGuard::new();

        let mut child = spawn_standin_tree(&pid_file);
        let leader_pid = child.id();
        let watchdog_pid = child
            .watchdog_id()
            .unwrap_or_else(|| panic!("parent-death watchdog should be armed"));
        guard.track_group(leader_pid);
        guard.track_pid(watchdog_pid);

        let sleep_pids = wait_for_pid_list(&pid_file, 2, Duration::from_secs(5));
        for &pid in &sleep_pids {
            guard.track_pid(pid);
        }
        let all_pids = [leader_pid, sleep_pids[0], sleep_pids[1], watchdog_pid];
        for pid in all_pids {
            assert!(
                process_is_alive(pid),
                "expected process {pid} to be alive before pipe close"
            );
        }

        child.close_watchdog_pipe_for_test();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut leader_reaped = false;
        let mut watchdog_reaped = false;
        loop {
            if !leader_reaped && child.try_wait().is_ok_and(|status| status.is_some()) {
                leader_reaped = true;
            }
            if !watchdog_reaped && child.try_wait_watchdog_for_test().is_ok_and(|status| status.is_some()) {
                watchdog_reaped = true;
            }
            if leader_reaped && watchdog_reaped && all_pids.iter().all(|&pid| !process_is_alive(pid)) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(leader_reaped, "stand-in leader {leader_pid} was not killed by watchdog");
        assert!(watchdog_reaped, "watchdog {watchdog_pid} did not exit after pipe close");
        for pid in all_pids {
            assert!(
                !process_is_alive(pid),
                "process {pid} stayed alive or unreaped after launcher pipe closed"
            );
        }
        guard.disarm();
    }

    #[test]
    fn a_normal_stop_kills_and_reaps_the_watchdog() {
        let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let pid_file = dir.path().join("standin.pids");
        let mut guard = ProcessCleanupGuard::new();

        let mut child = spawn_standin_tree(&pid_file);
        let leader_pid = child.id();
        let watchdog_pid = child
            .watchdog_id()
            .unwrap_or_else(|| panic!("parent-death watchdog should be armed"));
        guard.track_group(leader_pid);
        guard.track_pid(watchdog_pid);

        let sleep_pids = wait_for_pid_list(&pid_file, 2, Duration::from_secs(5));
        for &pid in &sleep_pids {
            guard.track_pid(pid);
        }
        let all_pids = [leader_pid, sleep_pids[0], sleep_pids[1], watchdog_pid];
        for pid in all_pids {
            assert!(process_is_alive(pid), "expected process {pid} to be alive before stop");
        }

        let status = kill_and_reap(&mut child, Duration::from_secs(5))
            .unwrap_or_else(|error| panic!("kill_and_reap failed: {error}"));
        assert!(status.is_some(), "stand-in leader should be reaped by kill_and_reap");
        assert!(
            !process_is_alive(leader_pid),
            "stand-in leader {leader_pid} stayed alive or zombie after kill_and_reap"
        );
        assert!(
            !process_is_alive(watchdog_pid),
            "watchdog {watchdog_pid} stayed alive or zombie after kill_and_reap"
        );
        assert!(
            wait_until_all_gone(&sleep_pids, Duration::from_secs(5)),
            "stand-in descendants {sleep_pids:?} stayed alive after kill_and_reap"
        );
        guard.disarm();
    }

    #[test]
    fn a_sigkilled_launcher_leaves_no_process_of_its_browser_tree() {
        let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let tree_pids_file = dir.path().join("tree.pids");
        let mut guard = ProcessCleanupGuard::new();

        let exe = std::env::current_exe().unwrap_or_else(|error| panic!("current_exe: {error}"));
        let mut helper = ChildGuard::new(
            Command::new(exe)
                .args([
                    "--exact",
                    SIGKILL_HELPER_TEST_NAME,
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(SIGKILL_HELPER_DIR_ENV, dir.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap_or_else(|error| panic!("spawn sigkill helper: {error}")),
        );

        let pids = wait_for_helper_pid_list(&mut helper, &tree_pids_file, 4, Duration::from_secs(10));
        guard.track_group(pids[0]);
        for &pid in &pids {
            guard.track_pid(pid);
            assert!(process_is_alive(pid), "expected helper tree process {pid} to be alive");
        }

        let mut unrelated_command = Command::new("/bin/sh");
        unrelated_command
            .args(["-c", "exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut unrelated = ChildGuard::new(
            unrelated_command
                .spawn()
                .unwrap_or_else(|error| panic!("spawn unrelated process: {error}")),
        );
        let unrelated_pid = unrelated.id();
        guard.track_group(unrelated_pid);
        assert!(
            process_is_alive(unrelated_pid),
            "expected unrelated process {unrelated_pid} to be alive"
        );

        let helper_pid = helper.id();
        let killed = Command::new("/bin/kill")
            .args(["-KILL", "--", &helper_pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        assert!(killed, "SIGKILL helper process {helper_pid}");
        let _ = helper.wait();

        assert!(
            wait_until_all_gone(&pids, Duration::from_secs(5)),
            "browser tree or watchdog PIDs {pids:?} survived SIGKILL of launcher {helper_pid}"
        );
        assert!(
            process_is_alive(unrelated_pid),
            "unrelated process {unrelated_pid} was killed by watchdog"
        );

        unrelated.kill_and_wait();
        assert!(
            !process_is_alive(unrelated_pid),
            "unrelated process {unrelated_pid} was not reaped"
        );
        guard.disarm();
    }

    #[test]
    #[ignore = "helper process invoked by a_sigkilled_launcher_leaves_no_process_of_its_browser_tree"]
    fn sigkill_launcher_helper() {
        let Some(dir) = std::env::var_os(SIGKILL_HELPER_DIR_ENV) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let standin_pids_file = dir.join("standin.pids");
        let mut child = spawn_standin_tree(&standin_pids_file);
        let sleep_pids = wait_for_pid_list(&standin_pids_file, 2, Duration::from_secs(5));
        let watchdog_pid = child
            .watchdog_id()
            .unwrap_or_else(|| panic!("parent-death watchdog should be armed in helper"));
        let tree_pids_tmp = dir.join("tree.pids.tmp");
        let tree_pids = dir.join("tree.pids");
        let leader_pid = child.id();
        let sleep_a = sleep_pids[0];
        let sleep_b = sleep_pids[1];
        let contents = format!("{leader_pid}\n{sleep_a}\n{sleep_b}\n{watchdog_pid}\n");
        std::fs::write(&tree_pids_tmp, contents).unwrap_or_else(|error| panic!("write helper pid file: {error}"));
        std::fs::rename(tree_pids_tmp, tree_pids).unwrap_or_else(|error| panic!("publish helper pid file: {error}"));
        std::thread::sleep(Duration::from_secs(60));
        let _ = kill_and_reap(&mut child, Duration::from_secs(3));
    }
}
