#[path="nvdriver.rs"]
mod driver;
use driver::{Discovery, Route, inventory_clean, preferred_abi};

fn main() {
    assert_eq!(driver::ID, "NVDriver v0.4.0");
    assert_eq!(driver::COMMIT, "84225abe7d4097cf51fb43c7fbe33441f9d38603");
    assert_eq!(driver::FALLBACK, "framebuffer+cpu");
    assert_eq!(preferred_abi(), Some("621.73.03"));
    assert!(inventory_clean());
    let mut d = Discovery::default();
    for (vid, class, sub) in [(0x1af4,3,0), (0x10de,4,3), (0x10de,3,1),
                               (0x1002,3,0), (0x8086,3,0), (0x10de,3,0x82)] {
        assert_eq!(d.offer(vid,0x2204,class,sub,None),Route::Other);
    }
    assert_eq!(d.displays,0);
    let mut offer = |id, sub| d.offer(0x10de,id,3,0,sub);
    for pair in [None,Some(u32::MAX)] {
        assert_eq!(offer(0x2204,pair), Route::Refused);
    }
    for id in [0xffff,0,0x20,0x1d83] {
        assert_eq!(offer(id,Some(0)), Route::Refused);
    }
    assert_eq!(offer(0x13bd,Some(0x1160_10de)),Route::NeedsVendorBackend("NVIDIA Tesla M10"));
    assert_eq!(offer(0x13bd,Some(0xffff_10de)),Route::Unknown);
    assert_eq!(offer(0x2204,Some(0)),Route::NeedsGsp("NVIDIA GeForce RTX 3090"));
    assert_eq!(d.offer(0x10de,0x25a2,3,2,Some(0x0b19_1028)),
               Route::NeedsGsp("NVIDIA GeForce RTX 3050 Laptop GPU"));
    assert_eq!((d.displays,d.candidates),(10,2));
    assert!(inventory_clean());
    let mut result = [0xac; 145];
    assert_eq!(driver::card_info(&mut result),0);
    assert_eq!(result[..144],[0;144]);
    assert_eq!(result[144],0xac);
    // Exercise exact subsystem matching across the upstream catalog. Some
    // rows are legitimately refused by the separate legacy branch gate.
    let mut matches = 0usize;
    for p in &nv_rs_core::hardware::PRODUCTS {
        let mut probe = Discovery::default();
        let sv = p.subvendor.unwrap_or(0);
        let sd = p.subdevice.unwrap_or(0);
        let route = probe.offer(0x10de,p.device,3,0,Some(sv as u32 | ((sd as u32)<<16)));
        if let Route::NeedsGsp(name) = route {
            assert!(!name.is_empty());
            assert_eq!(probe.candidates,1);
            let hit = nv_rs_core::hardware::product(p.device,sv,sd).unwrap();
            assert_ne!(hit.route,nv_rs_core::hardware::Route::Proprietary);
            matches += 1;
        } else {
            assert_eq!(probe.candidates,0);
        }
    }
    assert!(matches > 100 && inventory_clean());
    println!("NV_ROUTE provider={} preferred={} products={} gsp_rows={} registered=0 fallback={}",
             driver::ID,preferred_abi().unwrap(),nv_rs_core::hardware::PRODUCTS.len(),matches,driver::FALLBACK);
}
