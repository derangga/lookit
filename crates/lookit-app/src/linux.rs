//! What the app needs of a Linux desktop. There is no HUD, so it is little.

use std::path::PathBuf;

pub fn edit(file: PathBuf) -> std::io::Result<()> {
    // Waited for, on `edit`'s own thread, so that it leaves no zombie.
    let status = std::process::Command::new("xdg-open").arg(file).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("xdg-open: {status}")))
    }
}
