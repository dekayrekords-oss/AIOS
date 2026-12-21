//! Compile-time inclusion of the real shell parser and launch dispatch.
include!(concat!(env!("OUT_DIR"), "/shell_launch.rs"));

use std::cell::Cell;

#[test]
fn run_and_spawn_borrow_arguments_in_order() {
    for (kind, line, expected_command, selected) in [
        (LaunchKind::Run, &b"run demo alpha beta"[..], "run", 1),
        (LaunchKind::Spawn, &b"spawn demo alpha beta"[..], "spawn", 2),
    ] {
        let mut words = Words::new(line);
        assert_eq!(words.next(), Some(expected_command));
        let called = Cell::new(0);
        let check = |name: &str, args: &[&str], which| {
            assert_eq!(called.replace(which), 0, "exactly one launch");
            assert_eq!(name, "demo");
            assert_eq!(args, ["alpha", "beta"]);
            // Every argument and the program name still borrow this input line.
            for text in core::iter::once(name).chain(args.iter().copied()) {
                let start = text.as_ptr() as usize;
                let base = line.as_ptr() as usize;
                assert!(start >= base && start + text.len() <= base + line.len());
            }
        };
        assert!(dispatch_launch(kind, &mut words,
            |name, args| check(name, args, 1),
            |name, args| check(name, args, 2),
        ).is_ok());
        assert_eq!(called.get(), selected);
    }
}

#[test]
fn launch_argument_limit_accepts_empty_and_six_arguments() {
    for command in ["run", "spawn"] {
        for tail in ["demo", "demo 1 2 3 4 5 6", "demo 1 2 3 4 5 6 \t "] {
            let line = format!("{command} {tail}");
            let mut words = Words::new(line.as_bytes());
            assert_eq!(words.next(), Some(command));
            let called = Cell::new(0);
            let expected: &[&str] = if tail == "demo" { &[] } else { &["1", "2", "3", "4", "5", "6"] };
            let check = |name: &str, args: &[&str], which| {
                assert_eq!(called.replace(which), 0);
                assert_eq!(name, "demo");
                assert_eq!(args, expected);
            };
            let kind = if command == "run" { LaunchKind::Run } else { LaunchKind::Spawn };
            assert!(dispatch_launch(kind, &mut words,
                |name, args| check(name, args, 1),
                |name, args| check(name, args, 2),
            ).is_ok());
            assert_eq!(called.get(), if command == "run" { 1 } else { 2 });
        }
    }
}

#[test]
fn launch_argument_overflow_refuses_before_dispatch() {
    for command in ["run", "spawn"] {
        for tail in ["1 2 3 4 5 6 7", "1 2 3 4 5 6 \t 7 8"] {
            let line = format!("{command} demo {tail}");
            let mut words = Words::new(line.as_bytes());
            assert_eq!(words.next(), Some(command));
            let called = Cell::new(0);
            let kind = if command == "run" { LaunchKind::Run } else { LaunchKind::Spawn };
            assert!(matches!(dispatch_launch(kind, &mut words,
                |_, _| called.set(called.get() + 1),
                |_, _| called.set(called.get() + 1),
            ), Err(LaunchError::TooManyArguments)));
            assert_eq!(called.get(), 0, "refuse before either process operation");
            assert!(!words.tail().is_empty(), "the capped iterator left excess tokens");
        }
    }
}

#[test]
fn launch_missing_program_is_refused_before_dispatch() {
    for command in ["run", "spawn"] {
        let line = format!("{command} \t ");
        let mut words = Words::new(line.as_bytes());
        assert_eq!(words.next(), Some(command));
        let called = Cell::new(0);
        let kind = if command == "run" { LaunchKind::Run } else { LaunchKind::Spawn };
        assert!(matches!(dispatch_launch(kind, &mut words,
            |_, _| called.set(called.get() + 1),
            |_, _| called.set(called.get() + 1),
        ), Err(LaunchError::MissingProgram)));
        assert_eq!(called.get(), 0);
    }
}
