//! Offline provider boundary. Unsupported builds refuse validation.
use super::{Error,Result};

#[cfg(meow_openssl)]
extern "C" {
    fn meow_digest(data:*const u8,n:usize,out:*mut u8)->i32;
    fn meow_check(pk:*const u8,sig:*const u8,data:*const u8,n:usize)->i32;
}

#[cfg(meow_openssl)]
pub fn digest(data:&[u8])->Result<[u8;32]>{
    let mut out=[0;32];
    // SAFETY: The pointers live for this synchronous call, len is exact and
    // the adapter writes exactly the 32 bytes of a SHA-256 result.
    let ok=unsafe{meow_digest(data.as_ptr(),data.len(),out.as_mut_ptr())};
    if ok==1 {Ok(out)} else {Err(Error::Unavailable)}
}
#[cfg(meow_openssl)]
pub fn verify(pk:&[u8;32],sig:&[u8;64],data:&[u8])->Result<()>{
    if data.is_empty() {return Err(Error::Format);}
    // SAFETY: Fixed-size key and signature arrays, input borrowed for n bytes.
    // No pointer is retained by the adapter.
    let ok=unsafe{meow_check(pk.as_ptr(),sig.as_ptr(),data.as_ptr(),data.len())};
    if ok==1 {Ok(())} else {Err(Error::Signature)}
}
#[cfg(not(meow_openssl))]
pub fn digest(_: &[u8])->Result<[u8;32]>{Err(Error::Unavailable)}
#[cfg(not(meow_openssl))]
pub fn verify(_:&[u8;32],_:&[u8;64],_:&[u8])->Result<()>{Err(Error::Unavailable)}

#[cfg(all(meow_openssl, test))]
pub(crate) mod fixtures {
    use core::{ffi::c_void,ptr::NonNull};
    extern "C" {
        fn meow_fixture_new(pk:*mut u8)->*mut c_void;
        fn meow_fixture_sign(key:*mut c_void,inbuf:*const u8,len:usize,out:*mut u8)->i32;
        fn meow_fixture_drop(key:*mut c_void);
    }
    pub(crate) struct Issuer {
        handle:NonNull<c_void>,
        pub pk:[u8;32],
    }
    impl Issuer {
        pub fn fresh()->Self{
            let mut pk=[0;32];
            // SAFETY: The adapter accepts a 32-byte public output and transfers
            // sole ownership of a new opaque EVP handle, or returns null.
            let handle=NonNull::new(unsafe{meow_fixture_new(pk.as_mut_ptr())}).expect("fixture provider");
            Self{handle,pk}
        }
        pub fn sign(&self,msg:&[u8])->[u8;64]{
            let mut out=[0;64];
            // SAFETY: Live handle and slices of the fixed sizes expected by EVP.
            assert_eq!(unsafe{meow_fixture_sign(self.handle.as_ptr(),msg.as_ptr(),msg.len(),out.as_mut_ptr())},1);
            out
        }
    }
    impl Drop for Issuer{
        fn drop(&mut self){
            // SAFETY: Non-cloneable handle. Destructor runs once.
            unsafe{meow_fixture_drop(self.handle.as_ptr())}
        }
    }
}
