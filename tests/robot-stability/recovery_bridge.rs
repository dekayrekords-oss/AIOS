//! Synthetic, read-only disk exports and a separate import destination.
#[cfg(consume)]
use aios_vfs::selected::Right;
use desktop_apps::notes_client::Home;
#[cfg(consume)]
use desktop_apps::notes_client::Destination;
use std::{env,fs,io::Write,path::PathBuf};
use vault::{Vault,DRAFT};

const CONTENT:&str="Field notes\r\nCaf\u{e9} / \u{754c} / \u{1f43e}\nSecond line\t7\n";

fn file(name:&str)->PathBuf{
    let mut p=PathBuf::from(env!("CARGO_TARGET_DIR"));
    p.push(if cfg!(debug_assertions){"recovery-checked"}else{"recovery-optimized"});
    p.push(name);
    p
}
fn emit(name:&str,data:&[u8]){
    let mut out=fs::OpenOptions::new().write(true).create_new(true).open(file(name)).unwrap();
    out.write_all(data).unwrap();
    out.sync_all().unwrap();
    let mut permission=out.metadata().unwrap().permissions();
    permission.set_readonly(true);
    out.set_permissions(permission).unwrap();
    assert_eq!(fs::read(file(name)).unwrap(),data);
}
#[cfg(produce)]
#[test]
fn produce(){
    let mut src=Vault::seed(31,&[("source.txt",b"stable document")]).unwrap();
    let (generation,absent)=src.draft().unwrap();
    assert!(absent.is_none());
    let first=src.image();
    let second=src.checkpoint(generation,Some("earlier version")).unwrap();
    let current=src.checkpoint(second,Some(CONTENT)).unwrap();
    assert_eq!((generation,second,current),(1,2,3));
    let image=src.image();
    assert_eq!(first[..DRAFT],image[..DRAFT]);
    let mut cold=Vault::mount(31,&image).unwrap();
    cold.read_only();
    assert_eq!(cold.draft().unwrap(),(3,Some(CONTENT.as_bytes().to_vec())));
    assert_eq!(cold.image(),image);
    emit("draft.disk",&image[DRAFT]);
    emit("prior.disk",&first[DRAFT]);
    emit("source.disk",&image[0]);
    let gone=src.checkpoint(current,None).unwrap();
    assert_eq!(gone,4);
    emit("cleared.disk",&src.image()[DRAFT]);
}
#[cfg(consume)]
#[test]
fn consume(){
    let bytes=fs::read(file("returned/Recovery.txt")).unwrap();
    assert_eq!(bytes,CONTENT.as_bytes());
    let text=std::str::from_utf8(&bytes).unwrap();
    let mut dst=Vault::seed(54,&[("keep.txt",b"private")]).unwrap();
    let original=dst.image();
    let mut blocked=Vault::mount(54,&original).unwrap();
    let granted=blocked.approve(Right::Create,"Recovery.txt").unwrap();
    blocked.read_only();
    assert!(blocked.store(granted,Destination::Create,text).is_err());
    assert_eq!(blocked.image(),original);
    let denied=dst.approve(Right::Read,"keep.txt").unwrap();
    assert!(dst.store(denied,Destination::Create,text).is_err());
    assert_eq!(dst.image(),original);
    assert!(dst.approve(Right::Create,"keep.txt").is_err());
    let once=dst.approve(Right::Create,"Recovery.txt").unwrap();
    let saved=dst.store(once,Destination::Create,text).unwrap();
    assert_eq!(saved.name,"Recovery.txt");
    let image=dst.image();
    assert_eq!(image.len(),DRAFT+1);
    assert!(dst.store(once,Destination::Create,"repeat").is_err());
    assert_eq!(dst.image(),image);
    assert_eq!(image[0],original[0]);
    assert_eq!(image[2..],original[2..]);
    assert_ne!(image[1],original[1]);
    let mut cold=Vault::mount(54,&image).unwrap();
    let right=cold.approve(Right::Read,"Recovery.txt").unwrap();
    assert_eq!(cold.read(right).unwrap().1,bytes);
    assert!(cold.draft().unwrap().1.is_none());
    assert!(Vault::mount(31,&image).is_err());
    emit("restored.disk",&image[1]);
}
