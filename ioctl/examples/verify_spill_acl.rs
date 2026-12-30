use std::{env, fs, io, path::Path};

use anyhow::{Context, Result, ensure};
use oxmcp_ioctl::{RUN_TEXT, write_result};

fn main() -> Result<()> {
    let mode = env::args().nth(1).context("missing mode")?;
    let directory = env::temp_dir()
        .canonicalize()
        .context("opening redirected temp directory")?;
    ensure!(
        directory == env::current_dir()?.canonicalize()?.join("data"),
        "temporary path is outside the shared test directory"
    );

    let control = directory.join("control.txt");
    match mode.as_str() {
        "write" => {
            let text = "x".repeat(64 * 1024);
            let payload = serde_json::to_vec(&text)?;
            let mut notice = Vec::new();
            ensure!(
                write_result(&payload, false, true, RUN_TEXT, &mut notice, io::sink())?,
                "the CLI result did not succeed"
            );
            let notice = std::str::from_utf8(&notice)?;
            let (name, _) = notice
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("result saved to "))
                .and_then(|line| line.rsplit_once(" ("))
                .context("expected a spill notice with a path")?;
            let result = Path::new(name).canonicalize()?;
            ensure!(result.parent() == Some(&directory), "wrong result location");
            ensure!(
                fs::read_to_string(&result)? == text,
                "owner readback differs"
            );
            fs::write(
                control,
                result
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("spill filename is invalid")?,
            )?;
        }
        "read" => {
            let filename = fs::read_to_string(control).context("control was not readable")?;
            ensure!(
                filename.starts_with("oxmcp-result-")
                    && filename.ends_with(".txt")
                    && Path::new(&filename).components().count() == 1,
                "invalid control contents"
            );
            let error = fs::read(directory.join(filename))
                .expect_err("a distinct standard account could read the result");
            ensure!(
                error.raw_os_error() == Some(5),
                "expected Win32 ERROR_ACCESS_DENIED, got {error}"
            );
            fs::write(directory.join("reader-ok.txt"), "ERROR_ACCESS_DENIED")?;
        }
        _ => anyhow::bail!("unknown mode {mode}"),
    }
    Ok(())
}
