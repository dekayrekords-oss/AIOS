use aios_nvdriver as driver;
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
    let mut vendor = 0usize;
    let mut unknown = 0usize;
    let mut excluded = 0usize;
    let mut extras = 0usize;
    for p in &nv_rs_core::hardware::PRODUCTS {
        let mut probe = Discovery::default();
        let sv = p.subvendor.unwrap_or(0);
        let sd = p.subdevice.unwrap_or(0);
        let route = probe.offer(0x10de,p.device,3,0,Some(sv as u32 | ((sd as u32)<<16)));
        assert_eq!(probe.displays, 1);
        let hw = nv_rs_core::hardware::product(p.device, sv, sd);
        if !nv_rs_core::hardware::pci_admitted(3, 0, 0x10de, p.device, sv, sd) ||
            p.device == u16::MAX {
            assert_eq!(route, Route::Refused);
            excluded += 1;
        } else if let Some(actual) = hw {
            // Compare the upstream result with this input row, independently
            // of the provider's whole-catalog search. A stock hit cannot be
            // suppressed by the stock guard. Alias rows can resolve elsewhere.
            if actual.device == p.device && actual.subvendor == p.subvendor &&
                actual.subdevice == p.subdevice && actual.name == p.name &&
                actual.route == p.route {
                assert!(matches!(route, Route::NeedsVendorBackend(_) | Route::NeedsGsp(_)));
            }
            match route {
                Route::Refused => extras += 1,
                Route::NeedsVendorBackend(name) => {
                    assert_eq!(name, actual.name);
                    assert_eq!(actual.route, nv_rs_core::hardware::Route::Proprietary);
                    vendor += 1;
                }
                Route::NeedsGsp(name) => assert_eq!(name, actual.name),
                _ => panic!("upstream lookup and offer disagree"),
            }
        } else {
            assert_eq!(route, Route::Unknown);
            unknown += 1;
        }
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
    let total = nv_rs_core::hardware::PRODUCTS.len();
    assert_eq!((total,matches),(1129,825));
    assert_eq!(matches+vendor+unknown+excluded+extras,total);
    println!("NV_STOCK rows={total} gsp={matches} vendor={vendor} unknown={unknown} legacy_or_invalid={excluded} other_refusal={extras}");
    counter_checks();
    preflight();
    assert!(inventory_clean());
    println!("NV_ROUTE provider={} preferred={} products={} gsp_rows={} inventory=empty fallback={}",
             driver::ID,preferred_abi().unwrap(),total,matches,driver::FALLBACK);
}

fn counter_checks() {
    let mut cases = 0usize;
    for vendor in [0x1234,0x10de,0x1002] {
        for class in 0..=u8::MAX {
            for sub in 0..=u8::MAX {
                let mut scan=Discovery::default();
                let actual=scan.offer(vendor,0x2204,class,sub,None);
                let expects=vendor==0x10de && class==3 && (sub==0 || sub==2);
                assert_eq!(actual, if expects {Route::Refused} else {Route::Other});
                assert_eq!((scan.displays,scan.candidates),(u32::from(expects),0));
                cases+=1;
            }
        }
    }
    let mut scan=Discovery::default();
    assert_eq!(scan.offer(0x1234,0x1111,3,0,Some(0)),Route::Other);
    assert_eq!((scan.displays,scan.candidates),(0,0));
    assert_eq!(scan.offer(0x10de,0x2204,3,0,None),Route::Refused);
    assert_eq!((scan.displays,scan.candidates),(1,0));
    assert_eq!(scan.offer(0x10de,0x13bd,3,0,Some(0xffff_10de)),Route::Unknown);
    assert_eq!((scan.displays,scan.candidates),(2,0));
    assert_eq!(scan.offer(0x10de,0x13bd,3,0,Some(0x1160_10de)),
               Route::NeedsVendorBackend("NVIDIA Tesla M10"));
    assert_eq!((scan.displays,scan.candidates),(3,0));
    assert_eq!(scan.offer(0x10de,0x2204,3,0,Some(0)),Route::NeedsGsp("NVIDIA GeForce RTX 3090"));
    assert_eq!((scan.displays,scan.candidates),(4,1));
    assert!(inventory_clean());
    assert_eq!(cases,196608);
    println!("NV_COUNTERS matrix={cases} synthetic_displays={} gsp_candidates={} inventory=empty",
             scan.displays, scan.candidates);
}

fn check_text(want: driver::State) {
    assert_eq!(driver::state(), want);
    assert!(inventory_clean());
    for width in 0..=32 {
        let label = driver::status_text(width);
        if width < 3 {
            assert_eq!(label, None);
        } else {
            let label = label.unwrap();
            assert!(label.is_ascii() && label.len() <= width && label.ends_with("CPU"));
        }
    }
}

fn preflight() {
    use driver::{BootScan, State::*, ga102::PciFacts};
    check_text(Unscanned);
    assert_eq!(BootScan::default().publish(), Missing);
    check_text(Missing);
    assert_eq!(driver::status_text(21), Some("NVDriver v0.4.0 | CPU"));
    let good = PciFacts {
        vendor: 0x10de, device: 0x2204, revision: 0xa1, class_base: 3, class_sub: 0,
        bars: [0xc0000000, 128 << 30, 0, 160 << 30, 0, 0],
        bar_sizes: [16 << 20, 32 << 30, 0, 32 << 20, 0, 0],
        bar_is_io: [false;6],
        bar_is_64: [false,true,false,true,false,false],
        bar_prefetch: [false,true,false,true,false,false],
    };
    let mut rejected = 0;
    let mut scanner = BootScan::default();
    assert_eq!(scanner.probe(&good,None).1,Unsupported);
    assert_eq!(scanner.publish(),Unsupported);
    check_text(Unsupported);
    let mut single = BootScan::default();
    assert_eq!(single.probe(&PciFacts {device:0x13bd, ..good},
                            Some(0x1160_10de)).1, NeedsBackend);
    assert_eq!(single.publish(), NeedsBackend);
    check_text(NeedsBackend);

    let mut mixed = BootScan::default();
    assert_eq!(mixed.probe(&good,Some(0)).1, NeedsFirmware);
    for i in [0,1,3] {
        for mode in 0..7 {
            let mut bad = good;
            match mode {
                0 => bad.bars[i] = 0,
                1 => bad.bar_sizes[i] /= 2,
                2 => bad.bar_is_io[i] = true,
                3 => bad.bar_is_64[i] = !bad.bar_is_64[i],
                4 => bad.bar_prefetch[i] = !bad.bar_prefetch[i],
                5 => bad.bars[i] += 4096,
                _ => bad.bars[i] = u64::MAX - (bad.bar_sizes[i] - 1),
            }
            let mut one = BootScan::default();
            assert_eq!(one.probe(&bad, Some(0)).1, LayoutRefused);
            assert_eq!(one.publish(), LayoutRefused);
            assert_eq!(mixed.probe(&bad, Some(0)).1, LayoutRefused);
            rejected += 1;
        }
    }
    check_text(LayoutRefused);
    for (idx,addr) in [(0, 1 << 32), (3,good.bars[1]), (3,good.bars[0])] {
        let mut bad = good;
        bad.bars[idx] = addr;
        assert_eq!(mixed.probe(&bad, Some(0)).1, LayoutRefused);
        rejected += 1;
    }
    assert_eq!(mixed.probe(&PciFacts {vendor:0x1234, ..good},Some(0)).1,Missing);
    assert_eq!(mixed.probe(&PciFacts {device:0x25a2,class_sub:2,..good},
                           Some(0x0b19_1028)).1,Unsupported);
    assert_eq!(mixed.publish(), NeedsFirmware);
    check_text(NeedsFirmware);
    // A fresh empty walk must retire the last snapshot.
    assert_eq!(BootScan::default().publish(), Missing);
    check_text(Missing);
    assert_eq!(rejected,24);
    println!("NV_PREFLIGHT states=6 layout_refusals={} widths=33 inventory=empty maps=0",rejected);
}
