//! Host exercises against the same no_std library that the kernel consumes.
use aios_vfs::selected::{
    Action, Broker, Card, Channel, Fault, Grant, Revision, Right, Source, Subject,
    MAX_ENTRIES, MAX_FILE, MAX_PAGE,
};
use aios_vfs::selected::Source::DesktopSelection as Desktop;
use std::collections::BTreeMap;

fn id(process: u64) -> Subject {
    Subject { user: 4, process, service: 7, epoch: 3 }
}

fn setup() -> (Broker, Channel) {
    let mut b = Broker::new(20, b"Projects").unwrap();
    let c = b.bind(id(0x10002)).unwrap();
    (b, c)
}

fn card(b: &mut Broker, c: Channel, r: Right, name: &[u8]) -> Card {
    b.present(Desktop, 4, c, r, name, name.len(), 900).unwrap()
}

fn select(b: &mut Broker, c: Channel, r: Right, name: &[u8]) -> Grant {
    let ui = card(b, c, r, name);
    b.approve(Desktop, 4, &ui).unwrap()
}

fn put(b: &mut Broker, c: Channel, name: &[u8], data: &[u8]) -> Revision {
    let g = select(b, c, Right::Create, name);
    b.request(c).save(g, None, data, data.len(), false, || false).unwrap()
}

#[test]
fn approvals_match_the_exact_display_and_expire_on_every_controlled_change() {
    let (mut b, c) = setup();
    let ui = card(&mut b, c, Right::Create, b"notes.txt");
    assert_eq!(ui.recipient, id(0x10002));
    assert_eq!(ui.right, Right::Create);
    assert_eq!((ui.volume, ui.expires, ui.selected), (20, 900, None));
    assert_eq!((ui.folder.as_str(), ui.leaf.as_deref()), ("Projects", Some("notes.txt")));
    assert!(!ui.read_only);
    let mut edits: Vec<Box<dyn Fn(&mut Card)>> = vec![
        Box::new(|p| p.expires += 1), Box::new(|p| p.volume = 2),
        Box::new(|p| p.read_only = true), Box::new(|p| p.recipient.epoch = 4),
        Box::new(|p| p.recipient.user = 55), Box::new(|p| p.recipient.service = 9),
        Box::new(|p| p.recipient.process += 1), Box::new(|p| p.right = Right::Read),
        Box::new(|p| p.folder = "Home".into()), Box::new(|p| p.leaf = Some("other".into())),
    ];
    for change in edits.drain(..) {
        let shown = card(&mut b, c, Right::Create, b"notes.txt");
        let mut forged = shown.clone();
        change(&mut forged);
        assert_eq!(b.approve(Desktop, 4, &forged), Err(Fault::Denied));
        assert_eq!(b.approve(Desktop, 4, &shown), Err(Fault::Stale));
    }
    let now = card(&mut b, c, Right::Create, b"notes.txt");
    b.dismiss();
    assert_eq!(b.approve(Desktop, 4, &now), Err(Fault::Stale));
    let now = card(&mut b, c, Right::Create, b"notes.txt");
    b.approve(Desktop, 4, &now).unwrap();
    assert!(b.approve(Desktop, 4, &now).is_err());
}

#[test]
fn no_ambient_approval_from_text_helper_model_or_another_account() {
    let (mut b, c) = setup();
    for origin in [Source::ProcessText, Source::Assistant, Source::Forwarded] {
        assert_eq!(b.present(origin, 4, c, Right::Create, b"a", 1, 100), Err(Fault::Denied));
        let ui = card(&mut b, c, Right::Create, b"a");
        assert_eq!(b.approve(origin, 4, &ui), Err(Fault::Denied));
        b.dismiss();
    }
    assert_eq!(b.present(Desktop, 42, c, Right::Create, b"a", 1, 100), Err(Fault::Denied));
    let ui = card(&mut b, c, Right::Create, b"a");
    assert_eq!(b.approve(Desktop, 42, &ui), Err(Fault::Denied));
    for bad in [Subject { user: 0, ..id(2) }, id(0), Subject { service: 0, ..id(2) },
                Subject { epoch: 0, ..id(2) }] {
        assert!(matches!(b.bind(bad), Err(Fault::Denied)));
    }
}

#[test]
fn names_are_bytes_checked_before_any_vfs_normalization() {
    let (mut b, c) = setup();
    let bad: &[&[u8]] = &[b"", b"\0", b".", b"..", b"../a", b"//a", b"a/b", b"a/",
        b"a\\b", b"a:b", b"a.", b"a ", b" a", b"\xff", b"\xf0\x9f", b"e\n",
        "evil\u{202e}txt".as_bytes(), "\u{200d}".as_bytes(), b"z\0hidden"];
    for x in bad {
        assert_eq!(b.present(Desktop, 4, c, Right::Create, x, x.len(), 7), Err(Fault::Invalid));
    }
    let exact = vec![b'x'; 255 - 2 - "Projects".len()];
    put(&mut b, c, &exact, b"bound");
    let bigger = vec![b'x'; exact.len() + 1];
    assert_eq!(b.present(Desktop, 4, c, Right::Create, &bigger, bigger.len(), 9), Err(Fault::Invalid));
    for len in [0, 2, usize::MAX] {
        assert_eq!(b.present(Desktop, 4, c, Right::Create, b"a", len, 9), Err(Fault::Invalid));
    }
    let a = put(&mut b, c, "é".as_bytes(), b"A");
    let alt = put(&mut b, c, "e\u{301}".as_bytes(), b"B");
    assert_ne!(a, alt);
    let g = select(&mut b, c, Right::Read, "é".as_bytes());
    assert_eq!(b.request(c).read(g, alt, 1, || false), Err(Fault::Conflict));
    assert_eq!(b.request(c).read(g, a, 1, || false).unwrap().bytes, b"A");
}

#[test]
fn independent_rights_no_path_or_handle_can_open_a_sibling() {
    let (mut b, c) = setup();
    let a = put(&mut b, c, b"a", b"x");
    let z = put(&mut b, c, b"z", b"y");
    let read = select(&mut b, c, Right::Read, b"a");
    let write = select(&mut b, c, Right::Replace, b"a");
    let list = select(&mut b, c, Right::List, b"");
    let create = select(&mut b, c, Right::Create, b"b");
    let mut req = b.request(c);
    assert_eq!(req.read(read, z, 1, || false), Err(Fault::Conflict));
    for denied in [write, list, create] {
        assert_eq!(req.read(denied, a, 1, || false), Err(Fault::Denied));
    }
    for denied in [write, read, create] {
        assert_eq!(req.list(denied, None, 1, || false), Err(Fault::Denied));
    }
    for denied in [read, list, create] {
        assert_eq!(req.save(denied, Some(a), b"x", 1, false, || false), Err(Fault::Denied));
    }
    for denied in [read, list, write] {
        assert_eq!(req.save(denied, None, b"x", 1, false, || false), Err(Fault::Denied));
    }
    assert_eq!(req.save(write, Some(z), b"x", 1, false, || false), Err(Fault::Conflict));
    assert_eq!(req.save(write, Some(a), b"x", 1, true, || false), Err(Fault::NotDurable));
    assert_eq!(req.read(read, a, 1, || false).unwrap().bytes, b"x");
    req.relinquish(read).unwrap();
    assert_eq!(req.relinquish(read), Err(Fault::Denied));
    assert!(req.read(read, a, 1, || false).is_err());
}

#[test]
fn stale_generation_wrong_users_and_service_revocation() {
    let (mut b, c) = setup();
    let image = put(&mut b, c, b"p", b"t");
    let g = select(&mut b, c, Right::Read, b"p");
    let mut others = Vec::new();
    for claim in [id(4), Subject { user: 8, ..id(5) }, Subject { service: 9, ..id(6) },
                  Subject { epoch: 4, ..id(7) }, id(0x20002)] {
        let other = b.bind(claim).unwrap();
        assert_eq!(b.request(other).read(g, image, 1, || false), Err(Fault::Denied));
        assert_eq!(b.request(other).relinquish(g), Err(Fault::Denied));
        others.push(other);
    }
    assert!(b.bind(id(0x10002)).is_err());
    let active = select(&mut b, others[2], Right::Read, b"p");
    let pending = card(&mut b, c, Right::Read, b"p");
    b.revoke_service(7, 3);
    assert!(b.approve(Desktop, 4, &pending).is_err());
    assert_eq!(b.request(c).read(g, image, 1, || false), Err(Fault::Denied));
    let replacement = b.bind(id(0x10002)).unwrap();
    assert!(b.request(replacement).read(g, image, 1, || false).is_err());
    assert_eq!(b.request(others[2]).read(active, image, 1, || false).unwrap().bytes, b"t");
}

#[test]
fn removal_shadow_volume_reuse_and_mirrored_counters_never_revive_authority() {
    let (mut b, c) = setup();
    let (mut twin, other) = setup();
    let ca = card(&mut b, c, Right::Create, b"a");
    let cb = card(&mut twin, other, Right::Create, b"a");
    assert_ne!(ca, cb);
    assert_eq!(twin.approve(Desktop, 4, &ca), Err(Fault::Denied));
    b.dismiss();
    let a = put(&mut b, c, b"a", b"bytes");
    let backup = put(&mut twin, other, b"a", b"bytes");
    let g = select(&mut b, c, Right::Read, b"a");
    let h = select(&mut twin, other, Right::Read, b"a");
    assert_ne!(a, backup);
    assert_ne!(g, h);
    assert!(twin.request(other).read(g, backup, 1, || false).is_err());
    assert!(twin.request(c).read(h, backup, 1, || false).is_err());
    assert!(twin.request(other).read(h, a, 1, || false).is_err());
    b.detach();
    b.detach();
    assert!(b.request(c).read(g, a, 1, || false).is_err());
    assert!(b.bind(id(12)).is_err());
    assert_eq!(twin.request(other).read(h, backup, 1, || false).unwrap().bytes, b"bytes");
}

#[test]
fn listing_is_bounded_revocable_and_never_grants_a_read() {
    let (mut b, c) = setup();
    for i in (0..39).rev() {
        put(&mut b, c, format!("s{i:02}").as_bytes(), &[i]);
    }
    let g = select(&mut b, c, Right::List, b"");
    let other = select(&mut b, c, Right::List, b"");
    let mut cursor = None;
    let mut seen = Vec::new();
    for size in [0, MAX_PAGE + 1, usize::MAX] {
        assert_eq!(b.request(c).list(g, None, size, || false), Err(Fault::Invalid));
    }
    assert_eq!(b.request(c).list(g, None, 1, || true), Err(Fault::Cancelled));
    loop {
        let page = b.request(c).list(g, cursor, 7, || false).unwrap();
        assert!(page.entries.len() <= 7);
        for e in page.entries {
            assert_eq!(e.name, format!("s{:02}", seen.len()));
            assert_eq!(e.revision.bytes, 1);
            assert!(!e.read_only);
            assert_eq!(b.request(c).read(g, e.revision, 1, || false), Err(Fault::Denied));
            seen.push(e.name);
        }
        cursor = page.more;
        if cursor.is_none() { break; }
    }
    assert_eq!(seen.len(), 39);
    cursor = b.request(c).list(g, None, 2, || false).unwrap().more;
    assert!(cursor.is_some());
    assert_eq!(b.request(c).list(other, cursor, 2, || false), Err(Fault::Stale));
    b.rename(b"s01", b"x").unwrap();
    assert_eq!(b.request(c).list(g, cursor, 2, || false), Err(Fault::Stale));
}

#[test]
fn aba_and_unrelated_absence_races_require_fresh_selection() {
    let (mut b, c) = setup();
    let a = put(&mut b, c, b"a", b"same");
    let g = select(&mut b, c, Right::Read, b"a");
    let w = select(&mut b, c, Right::Replace, b"a");
    let create = select(&mut b, c, Right::Create, b"beside");
    b.rename(b"a", b"z").unwrap();
    let after = b.rename(b"z", b"a").unwrap();
    assert_ne!(a, after);
    assert_eq!(b.request(c).read(g, a, 1, || false), Err(Fault::Conflict));
    assert_eq!(b.request(c).save(w, Some(a), b"changed", 7, false, || false), Err(Fault::Conflict));
    assert_eq!(b.request(c).save(create, None, b"", 0, false, || false), Err(Fault::Conflict));
    let one = select(&mut b, c, Right::Create, b"same-name");
    let two = select(&mut b, c, Right::Create, b"same-name");
    b.request(c).save(one, None, b"first", 5, false, || false).unwrap();
    assert_eq!(b.request(c).save(two, None, b"other", 5, false, || false), Err(Fault::Conflict));
    assert_eq!(b.rename(b"a", b"same-name"), Err(Fault::Conflict));
    assert_eq!(b.present(Desktop, 4, c, Right::Create, b"a", 1, 45), Err(Fault::Conflict));
    let new = select(&mut b, c, Right::Read, b"a");
    assert_eq!(b.request(c).read(new, after, 2, || false).unwrap().bytes, b"same");
}

#[test]
fn readonly_expiry_revocation_and_clock_regression_are_closed() {
    let (mut b, c) = setup();
    let rev = put(&mut b, c, b"data", b"ok");
    let write = select(&mut b, c, Right::Replace, b"data");
    b.set_read_only(true);
    for right in [Right::Create, Right::Replace] {
        assert_eq!(b.present(Desktop, 4, c, right, b"data", 4, 10), Err(Fault::ReadOnly));
    }
    let ui = card(&mut b, c, Right::Read, b"data");
    assert!(ui.read_only);
    let r = b.approve(Desktop, 4, &ui).unwrap();
    b.advance(899).unwrap();
    assert!(b.request(c).read(r, rev, 1, || false).unwrap().read_only);
    b.advance(900).unwrap();
    assert!(b.request(c).read(r, rev, 1, || false).is_err());
    assert_eq!(b.advance(899), Err(Fault::Invalid));
    assert_eq!(b.present(Desktop, 4, c, Right::Read, b"data", 4, 900), Err(Fault::Expired));
    b.set_read_only(false);
    assert!(b.request(c).save(write, Some(rev), b"", 0, false, || false).is_err());
    let ui = b.present(Desktop, 4, c, Right::Read, b"data", 4, 901).unwrap();
    b.advance(901).unwrap();
    assert!(b.approve(Desktop, 4, &ui).is_err());
}

#[test]
fn frozen_read_empty_unicode_exact_length_capacity_and_cancel_at_every_chunk() {
    let (mut b, c) = setup();
    let empty = put(&mut b, c, b"empty", &[]);
    let r = select(&mut b, c, Right::Read, b"empty");
    assert_eq!(b.request(c).read(r, empty, 1, || false).unwrap().bytes.len(), 0);
    let leaf = "📘".as_bytes();
    let content = "éλλ𝄞家 \0abc".as_bytes();
    let revision = put(&mut b, c, leaf, content);
    let grant = select(&mut b, c, Right::Read, leaf);
    for step in 1..=content.len()+1 {
        for stop in 1..=2+content.len().div_ceil(step) {
            let mut seen = 0;
            let out = b.request(c).read(grant, revision, step, || {
                seen += 1;
                seen == stop
            });
            assert_eq!(out, Err(Fault::Cancelled));
            assert_eq!(b.request(c).read(grant, revision, step, || false).unwrap().bytes, content);
        }
    }
    for step in [0, MAX_FILE + 1, usize::MAX] {
        assert_eq!(b.request(c).read(grant, revision, step, || false), Err(Fault::Invalid));
    }
    let g = select(&mut b, c, Right::Replace, leaf);
    for len in [0, content.len() - 1, usize::MAX] {
        assert_eq!(b.request(c).save(g, Some(revision), content, len, false, || false), Err(Fault::Invalid));
    }
    let large = vec![0x5a; MAX_FILE + 1];
    assert_eq!(b.request(c).save(g, Some(revision), &large, large.len(), false, || false), Err(Fault::Capacity));
    for stop in [1, 2] {
        let mut count = 0;
        let result = b.request(c).save(g, Some(revision), &[], 0, false, || {
            count += 1; count == stop
        });
        assert_eq!(result, Err(Fault::Cancelled));
        assert_eq!(b.request(c).read(grant, revision, 1, || false).unwrap().bytes, content);
    }
    let full = &large[..MAX_FILE];
    let v = b.request(c).save(g, Some(revision), full, full.len(), false, || false).unwrap();
    let new = select(&mut b, c, Right::Read, leaf);
    assert_eq!(b.request(c).read(new, v, 73, || false).unwrap().bytes, full);
}

#[test]
fn directory_bounds_allow_updates_but_reject_a_new_leaf() {
    let (mut b, c) = setup();
    let a = put(&mut b, c, b"0", b"");
    for i in 1..MAX_ENTRIES { put(&mut b, c, i.to_string().as_bytes(), b"x"); }
    let g = select(&mut b, c, Right::Create, b"extra");
    assert_eq!(b.request(c).save(g, None, b"", 0, false, || false), Err(Fault::Capacity));
    let w = select(&mut b, c, Right::Replace, b"0");
    b.request(c).save(w, Some(a), b"ok", 2, false, || false).unwrap();
    let v = card(&mut b, c, Right::Read, b"0");
    assert_eq!(v.selected.unwrap().bytes, 2);
}

#[test]
fn audit_is_bounded_and_redacted() {
    let (mut b, c) = setup();
    let v = put(&mut b, c, b"private_name", b"private_data");
    let g = select(&mut b, c, Right::Read, b"private_name");
    for _ in 0..100 {
        assert_eq!(b.request(c).read(g, v, 2, || true), Err(Fault::Cancelled));
    }
    b.revoke(g).unwrap();
    let audit = b.recent().collect::<Vec<_>>();
    assert_eq!(audit.len(), 32);
    assert_eq!(audit[0].action, Action::Revoke);
    assert_eq!(audit[0].error, None);
    assert!(audit[1..].iter().all(|x| x.action == Action::Read && x.error == Some(Fault::Cancelled)));
    assert!(!format!("{audit:?}").contains("private"));
}

#[test]
fn deterministic_grant_churn_matches_an_independent_snapshot() {
    let (mut b, c) = setup();
    let mut state: BTreeMap<String, (Revision, Vec<u8>)> = BTreeMap::new();
    let mut rng = 2309123u32;
    let mut writes = 0;
    for generation in 0u64..12_000 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let key = format!("item-{}", (rng >> 16) % 43);
        let leaf = key.as_bytes();
        let bytes = generation.to_le_bytes();
        if let Some((rev, content)) = state.get_mut(&key) {
            let reader = select(&mut b, c, Right::Read, leaf);
            assert_eq!(b.request(c).read(reader, *rev, (rng as usize % 9) + 1, || false).unwrap().bytes, *content);
            if rng % 5 < 3 {
                let a = select(&mut b, c, Right::Replace, leaf);
                let loser = select(&mut b, c, Right::Replace, leaf);
                let new = b.request(c).save(a, Some(*rev), &bytes, 8, false, || false).unwrap();
                assert_ne!(new, *rev);
                assert_eq!(b.request(c).save(loser, Some(*rev), &[], 0, false, || false), Err(Fault::Conflict));
                assert_eq!(b.request(c).read(reader, *rev, 1, || false), Err(Fault::Conflict));
                b.revoke(loser).unwrap();
                *rev = new;
                *content = bytes.to_vec();
                writes += 1;
            }
            b.revoke(reader).unwrap();
        } else {
            state.insert(key.clone(), (put(&mut b, c, leaf, &bytes), bytes.to_vec()));
        }
    }
    assert_eq!(state.len(), 43);
    assert!(writes > 6000);
    for (name, (v, bytes)) in state {
        let g = select(&mut b, c, Right::Read, name.as_bytes());
        assert_eq!(b.request(c).read(g, v, 3, || false).unwrap().bytes, bytes);
    }
}
