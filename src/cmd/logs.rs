use std::path::PathBuf;

use crate::Result;
use crate::tart::log_path;

/// Show the tart-run stderr log for a VM.
///
/// If `follow` is true, tail the file (like `tail -f`).
pub async fn run(vm_name: &str, follow: bool) -> Result<()> {
    let path: PathBuf = log_path(vm_name);

    if !path.exists() {
        return Err(crate::TachikomaError::Vm(format!(
            "No log file found for VM '{vm_name}' at {}",
            path.display()
        )));
    }

    if follow {
        follow_file(&path).await
    } else {
        let contents = tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| crate::TachikomaError::Vm(format!("Failed to read log: {e}")))?;
        print!("{contents}");
        Ok(())
    }
}

async fn follow_file(path: &std::path::Path) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader};

    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| crate::TachikomaError::Vm(format!("Failed to open log: {e}")))?;

    // Print whatever is already in the file first
    let metadata = file
        .metadata()
        .await
        .map_err(|e| crate::TachikomaError::Vm(format!("Failed to stat log: {e}")))?;
    let initial_len = metadata.len();
    let mut reader = BufReader::new(&mut file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => print!("{line}"),
            Err(e) => {
                return Err(crate::TachikomaError::Vm(format!(
                    "Failed to read log: {e}"
                )));
            }
        }
    }

    // Now poll for new content, sleeping 100 ms between reads.
    let mut current_pos = initial_len;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let metadata = file
            .metadata()
            .await
            .map_err(|e| crate::TachikomaError::Vm(format!("Failed to stat log: {e}")))?;
        let new_len = metadata.len();
        if new_len < current_pos {
            // File was truncated/rotated; seek to beginning.
            file.seek(std::io::SeekFrom::Start(0))
                .await
                .map_err(|e| crate::TachikomaError::Vm(format!("Seek failed: {e}")))?;
            current_pos = 0;
        }
        if new_len > current_pos {
            file.seek(std::io::SeekFrom::Start(current_pos))
                .await
                .map_err(|e| crate::TachikomaError::Vm(format!("Seek failed: {e}")))?;
            let mut reader = BufReader::new(&mut file);
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => print!("{line}"),
                    Err(e) => {
                        return Err(crate::TachikomaError::Vm(format!(
                            "Failed to read log: {e}"
                        )));
                    }
                }
            }
            current_pos = new_len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_run_returns_error_when_log_missing() {
        let result = run("nonexistent-vm-for-test", false).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("No log file found"), "got: {err}");
    }
}
