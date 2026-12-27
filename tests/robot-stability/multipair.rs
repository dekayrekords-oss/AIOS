//! Extra coverage for the two supported rotary layouts and hot restart.
use aios_gguf::{context_gguf, CpuCaps, Error, Gguf, KvCache, ScratchLayout, Zone};
use aios_gguf::gguf::Arch;
use aios_gguf::model::{build_rope, forward_zone, rope_table_floats};

#[test]
fn rotary_pair_layouts_and_overflow() {
    let mut bytes = [0u8; 4096];
    let gguf = Gguf::parse(context_gguf(&mut bytes).unwrap()).unwrap();
    let mut cfg = gguf.config().unwrap();
    let mut checks = 0usize;
    for arch in [Arch::Llama, Arch::Qwen2] {
        cfg.arch = arch;
        for width in [4usize, 8, 16, 32, 64] {
            cfg.dim = width * cfg.heads;
            cfg.rope_dim = width;
            cfg.validate().unwrap();
            assert_eq!(rope_table_floats(&cfg, usize::MAX), usize::MAX);
            assert_eq!(build_rope(&cfg, usize::MAX, &mut [], &mut []).unwrap_err(), Error::Overflow);
            for rows in [1usize, 2, 4, 16] {
                let exact = rows * width / 2;
                let mut c = vec![-4.; exact + width];
                let mut s = vec![-7.; exact + 3];
                let mut c2 = vec![0.; exact];
                let mut s2 = vec![0.; exact];
                let table = build_rope(&cfg, rows, &mut c, &mut s).unwrap();
                let reference = build_rope(&cfg, rows, &mut c2, &mut s2).unwrap();
                for base in [0usize, 1, 17] {
                    let original: Vec<f32> = (0..width + base).map(|i| (i + 1) as f32 / 9.).collect();
                    for pos in 0..rows {
                        let mut a = original.clone();
                        let mut b = original.clone();
                        table.apply(&mut a, base, pos).unwrap();
                        reference.apply(&mut b, base, pos).unwrap();
                        assert_eq!(a, b);
                        assert_eq!(&a[..base], &original[..base]);
                        if pos == 0 { assert_eq!(a, original); }
                        checks += 1;
                    }
                    for (at, pos) in [(base + 1, rows - 1), (base, rows), (usize::MAX, 0),
                                      (base, usize::MAX), (base, usize::MAX / (width / 2))] {
                        let mut a = original.clone();
                        assert_eq!(table.apply(&mut a, at, pos), Err(Error::InvalidRope));
                        assert_eq!(a, original);
                        checks += 1;
                    }
                }
            }
        }
    }
    assert_eq!(checks, 1290);
    println!("\nMULTIPAIR layouts=2 widths=5 checks={checks}");
}

fn stream(reject: bool) -> Vec<u32> {
    let mut bytes = [0u8; 4096];
    let model = Gguf::parse(context_gguf(&mut bytes).unwrap()).unwrap();
    let cfg = model.config().unwrap();
    let mut pk = [0.; 64];
    let mut pv = [0.; 64];
    let mut dk = [0.; 64];
    let mut dv = [0.; 64];
    let mut ek = [0.; 64];
    let mut ev = [0.; 64];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 1, 3, 4,
    ).unwrap();
    let layout = ScratchLayout::new(&cfg, 8).unwrap();
    let small = ScratchLayout::new(&cfg, 1).unwrap();
    let mut buf = vec![0.; layout.total_floats()];
    let mut short = vec![0.; small.total_floats()];
    let mut scratch = layout.split(&mut buf).unwrap();
    let mut limited = small.split(&mut short).unwrap();
    let mut c = [0.; 32];
    let mut s = [0.; 32];
    let rope = build_rope(&cfg, 8, &mut c, &mut s).unwrap();
    let mut row = Vec::new();
    let cpu = CpuCaps::BASELINE;
    forward_zone(&model, &cfg, 1, 0, &mut kv, &mut scratch, &rope, Zone::Pinned, cpu).unwrap();
    for i in 0..4096usize {
        if i % 29 == 0 { kv.zone_reset(Zone::Ephemeral); }
        let zone = if i % 3 == 0 { Zone::Delta } else { Zone::Ephemeral };
        let id = (i ^ (i / 7)) % cfg.vocab_size;
        let pos = i % 8;
        if reject {
            let before = scratch.logits.to_vec();
            let other = (id + 1) % cfg.vocab_size;
            assert_eq!(forward_zone(&model, &cfg, other, 8, &mut kv, &mut scratch, &rope, zone, cpu),
                Err(Error::InvalidRope));
            assert_eq!(forward_zone(&model, &cfg, other, pos, &mut kv, &mut limited, &rope, zone, cpu),
                Err(Error::BufferTooSmall));
            assert_eq!(scratch.logits, &before[..]);
        }
        forward_zone(&model, &cfg, id, pos, &mut kv, &mut scratch, &rope, zone, cpu).unwrap();
        assert!(scratch.logits.iter().all(|v| v.is_finite()));
        row.extend(scratch.logits.iter().map(|x| x.to_bits()));
        row.push(kv.total_tokens() as u32);
        row.push(kv.evictions() as u32);
        for name in [Zone::Pinned, Zone::Delta, Zone::Ephemeral] {
            let z = kv.zone(name);
            row.push(z.len() as u32);
            for r in 0..z.len() {
                let (k, v) = z.row(0, r).unwrap();
                row.extend(k.iter().chain(v).map(|x| x.to_bits()));
            }
        }
    }
    row
}

#[test]
fn refusal_storm_preserves_bitwise_continuation() {
    let original = stream(false);
    let retry = stream(true);
    assert_eq!(original.len(), retry.len());
    assert_eq!(original.iter().zip(&retry).position(|(a, b)| a != b), None);
    println!("\nCONTINUITY updates=4096 refusals=8192 differences=0 words={}", original.len());
}
