//! Same-host virtual COM2 companion. No TCP listener, command execution,
//! guest folders, API keys or inference service. Supply only a verified GGUF
//! and a QEMU socket inside a private directory.
#[cfg(unix)]
mod model;
#[cfg(unix)]
mod peer;
#[cfg(unix)]
fn main() -> std::io::Result<()> {
    use std::{env, fs, io, os::unix::net::UnixStream};
    let args: Vec<_> = env::args_os().collect();
    if args.len() != 3 {
        return Err(io::Error::other("usage: meow_companion MODEL.gguf COM2.sock"));
    }
    let meta = fs::symlink_metadata(&args[1])?;
    if !meta.is_file() || meta.len() != 675_710_816 {
        return Err(io::Error::other("expected verified Qwen2.5 0.5B Q8_0 file"));
    }
    let bytes = fs::read(&args[1])?;
    let model = model::Model::load(&bytes).map_err(|err| io::Error::other(format!("{err:?}")))?;
    let socket = UnixStream::connect(&args[2])?;
    eprintln!("MEOW_MODEL_READY arch=qwen2 layers=24 bytes={} mode=cpu", bytes.len());
    peer::serve(socket, model)
}
#[cfg(not(unix))]
fn main() {
    eprintln!("The MEOW companion requires a private Unix domain socket.");
    std::process::exit(1);
}
