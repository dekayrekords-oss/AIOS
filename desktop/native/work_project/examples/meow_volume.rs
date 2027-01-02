//! Offline provisioner and read-only validator for private QEMU project files.
//! An identity tag rejects accidental media mixups. It is not a password.
#![forbid(unsafe_code)]
use aios_storage_block::MemoryBlock;
use aios_vfs::selected::Right;
use desktop_apps::notes_client::Home;
use std::{env,fs,io::{self,Read,Write},path::Path};
use vault::Vault;
use work_store::{fixture,Owner,Store,SECTORS};

fn owner(label: &str) -> Result<Owner,String> {
    if label.len()!=32 || !label.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("expected 32 lowercase hex digits".into());
    }
    let mut id = [0u8;16];
    for (i,b) in id.iter_mut().enumerate() {
        *b=u8::from_str_radix(&label[i*2..i*2+2],16).map_err(|_|"label")?;
    }
    Owner::new(id,work_runtime::Session::workspace_user()).map_err(|_|"invalid identity".into())
}

fn initialize(path: &Path, id: Owner) -> Result<(),String> {
    let vault=Vault::seed(id.user(),&[]).map_err(|_|"initial vault")?;
    let bytes=fixture(id,&vault.image()).map_err(|_|"provision")?;
    let mut options=fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f=options.open(path).map_err(|e|format!("create new volume: {e}"))?;
    f.write_all(&bytes).and_then(|_|f.sync_all()).map_err(|e|format!("write: {e}"))?;
    Ok(())
}

fn inspect(path: &Path, id: Owner, name: Option<&str>) -> Result<(),String> {
    let length=512*SECTORS;
    let m=fs::symlink_metadata(path).map_err(|_|"missing volume")?;
    if !m.is_file() || m.len()!=length { return Err("expected a regular project file".into()); }
    let mut bytes=Vec::new();
    fs::File::open(path).map_err(|_|"open")?.take(length+1)
        .read_to_end(&mut bytes).map_err(|_|"read")?;
    if bytes.len() as u64!=length { return Err("changed length".into()); }
    let mut dev=MemoryBlock::new(bytes,512);
    dev.set_read_only(true);
    let store=Store::open(dev,id).map_err(|e|format!("invalid project: {e:?}"))?;
    let mut vault=Vault::mount(id.user(),&store.image().map_err(|_|"image")?)
        .map_err(|_|"invalid vault")?;
    let draft=vault.draft().map_err(|_|"draft read")?.1.is_some();
    println!("MEOW_VOLUME version={} bytes={} draft={draft}",store.version(),length);
    if let Some(file)=name {
        let mut expected=Vec::new();
        io::stdin().lock().take(65537).read_to_end(&mut expected).map_err(|_|"expected input")?;
        let grant=vault.approve(Right::Read,file).map_err(|_|"named file missing")?;
        let (_,content)=vault.read(grant).map_err(|_|"read named file")?;
        if expected.len()>65536 || content!=expected { return Err("named contents differ".into()); }
        println!("MEOW_VOLUME named_bytes={} exact=true",content.len());
    }
    Ok(())
}

fn main() -> Result<(),String> {
    let args:Vec<_>=env::args().skip(1).collect();
    match args.as_slice() {
        [op,path,label] if op=="init" || op=="check" => {
            let id=owner(label)?;
            if op=="init" { initialize(Path::new(path),id)?; }
            inspect(Path::new(path),id,None)
        }
        [op,path,label,name] if op=="verify" => inspect(Path::new(path),owner(label)?,Some(name)),
        _=>Err("usage: meow_volume init|check PATH LABEL, or verify PATH LABEL NAME < expected".into()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn labels_are_exact() {
        for input in ["", "00", &"0".repeat(32), &"a".repeat(33), &"F".repeat(32), &"é".repeat(16)] {
            assert!(super::owner(input).is_err());
        }
        assert!(super::owner(&"a".repeat(32)).is_ok());
    }
}
