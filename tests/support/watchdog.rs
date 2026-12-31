//! Bound test subprocesses and always reap a stalled child.
use std::time::Duration;

pub fn wait_for_exit(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus, String> {
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Cannot wait for test child: {error}"));
            }
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            child.wait().map_err(|error| error.to_string())?;
            return Err(format!(
                "Timed out after {timeout:?}; child killed and reaped"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
