
// Read back actual shared frames and feed their predictions to the live gate.
// Do not give the classifier a class, a phase, or an expected direction.
#[test]
fn vehicle_clearance_includes_the_dark_edges() {
    let mut missed = [0usize; 3];
    let mut reopened = [0usize; 3];
    let mut center = 0usize;
    let mut clean = 0usize;
    let mut trials = 0usize;
    let mut stops = 0usize;
    let mut faults = 0usize;
    for label in [2usize, 3] {
        for at_left in [true, false] {
            for phase in 0..40usize {
                for offset in 0..6usize {
                    // Distinct vehicles require the full [31,65) protected lane.
                    let x = if at_left { 64 - offset } else { 31 + offset };
                    for kind in 0..3usize {
                        let pages = Pages::new();
                        let camera = pages.camera();
                        let mut gate = Gate::new(ARM);
                        let mut image = [0; PIXELS];
                        let mut observed = [0; PIXELS];
                        let mut caps = [0; 9];
                        for (t, entry) in caps.iter_mut().enumerate() {
                            let seq = t as u64 + 1;
                            let ns = ARM + seq * vision_wire::PERIOD;
                            let base = ((label - 1) * 12 + (phase + t) % 12) * scene::BYTES;
                            let plate = scene::PHOTOS[base..base + scene::BYTES].try_into().unwrap();
                            let left = if at_left { 4 } else { 66 };
                            scene::expose(&mut image, Some(plate), left, 19, 26, 248, (phase + t) % 40);
                            if (3..6).contains(&t) {
                                let y = 10 + (phase * 7 + t * 3) % 40;
                                let a = y * W + x;
                                match kind {
                                    0 => {
                                        for b in 0..6 {
                                            image[a + b * W] = 0;
                                        }
                                    }
                                    1 => {
                                        // Within the old coarse color envelope but not the weave.
                                        for b in 0..4 {
                                            image[a + b * W] = rgb(1, 9, 7);
                                        }
                                    }
                                    _ => {
                                        // Match a normal belt color, with the wrong alignment.
                                        image[a] = if image[a] == rgb(1, 4, 4) {
                                            rgb(1, 5, 4)
                                        } else {
                                            rgb(1, 4, 4)
                                        };
                                    }
                                }
                            }
                            let id = camera.publish(seq, ns, &image).unwrap();
                            assert_eq!(camera.newer(seq - 1, &mut observed), Some(id));
                            assert!(observed == image);
                            let pred = classify(&observed, WEIGHTS);
                            let packet = raw(Reading { id, start: ns + 1, end: ns + 2, pred });
                            assert!(gate.check(Some(packet), camera, ns + 3));
                            assert_eq!(gate.latest().id, id);
                            *entry = gate.cap;
                            if !(3..6).contains(&t) {
                                assert_eq!(pred.label, label as u64, "clean {phase} {t} {left}");
                                assert_eq!(limit(pred), (CRAWL, SIDE));
                                clean += 1;
                            } else {
                                let permit = usize::from(gate.cap != 0);
                                if offset == 5 {
                                    center += permit;
                                } else {
                                    missed[kind] += permit;
                                }
                                faults += 1;
                            }
                        }
                        assert_eq!(gate.frames, 9);
                        assert_eq!(gate.skipped, 0);
                        assert_eq!(&caps[0..3], &[0, 0, CRAWL]);
                        assert_eq!(caps[8], CRAWL);
                        reopened[kind] += usize::from(caps[6] != 0 || caps[7] != 0);
                        stops += usize::from(caps[3..8] == [0; 5]);
                        trials += 1;
                    }
                }
            }
        }
    }
    println!("PERIMETER trials={trials} clean={clean} altered={faults} permits={missed:?} center_permits={center} early={reopened:?} held_until_fresh={stops}");
    assert_eq!((trials, clean, faults), (2880, 17280, 8640));
    assert_eq!((missed, center, reopened, stops), ([0; 3], 0, [0; 3], trials));
}
