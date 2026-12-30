"""Free hosted build only. No launch path."""
from pathlib import Path
import hashlib
import json
import os
import re
import runpy
import shutil
import stat
import subprocess as sp
import sys
import tempfile

ROOT = Path.cwd()
TEST = ROOT / "tests/robot-stability"
TEMP = Path(os.environ["RUNNER_TEMP"])
STOCK = TEMP / "aios-verified-media"
TARGET = "x86_64-unknown-uefi"
PIN = "cb8490ebebe2396fb8684a966031605d53684d31c1a8669a0e532986d76becce"
MODS = [["aios_vfs","storage/vfs/src/lib.rs",[]],
        ["aios_text_render","desktop/text/src/lib.rs",[]],
        ["aios_ps2kbd","drivers/ps2kbd/src/lib.rs",[]],
        ["aios_storage_block","storage/block/src/lib.rs",[]],
        ["publication","tests/robot-stability/atomic_publication.rs",["--cfg","volatile_turn"]],
        ["desktop_apps","tests/robot-stability/files_window.rs",[]],
        ["work_shell","kernel/src/desktop/work_shell.rs",[]],
        ["decisions","system/decision-engine/contracts/src/lib.rs",[]],
        ["project_reader","kernel/src/desktop/project_inspector.rs",[]],
        ["change_preview","kernel/src/desktop/change_preview.rs",[]],
        ["vault","tests/robot-stability/notes_service.rs",["--cfg","work_profile","--cfg","review_control","--cfg","volatile_turn"]],
        ["archive_reader","tests/robot-stability/archive_reader.rs",[]],
        ["work_input","kernel/src/desktop/work_input.rs",[]],
        ["work_store","kernel/src/desktop/work_store.rs",[]],
        ["work_runtime","kernel/src/desktop/work_runtime.rs",[]],
        ["work_path","kernel/src/desktop/work_path.rs",[]],
        ["work_owner","tests/robot-stability/work_owner.rs",[]],
        ["work_station","tests/robot-stability/work_station.rs",[]]]
EDITS = {
  "kernel/src/main.rs": [
    [
      "mod bootcfg;",
      "mod bootcfg;\nmod work_entry;"
    ],
    [
      "    // Block storage bring-up. Diagnostics only: the block probe prints\n    // `[BLK]` lines and the filesystem gate prints `[FS]` lines, and neither\n    // emits the [TEST:*] markers the runner tallies, so a machine without a\n    // virtio-blk device is still a clean run.\n    let fixture_devices = storage::probe::run();\n    storage::fsprobe::run(fixture_devices);",
      "    // Separate workspace image. An invalid request parks before storage.\n    let pending_workspace = work_entry::inspect();"
    ],
    [
      "    if boot_mode.runs_the_battery() \u007b",
      "    let ticket = work_entry::confirm(pending_workspace, boot_mode);\n    if boot_mode == bootcfg::BootMode::Desktop \u007b\n        arch::x86_64::smp::report_latched_ap_halts();\n        work_entry::run(ticket);\n    \u007d\n    // Legacy selftest path is unavailable in the dedicated image.\n    if boot_mode.runs_the_battery() \u007b\n        let fixture_devices = storage::probe::run();\n        storage::fsprobe::run(fixture_devices);"
    ]
  ],
  "kernel/src/mm/heap.rs": [
    [
      "const HEAP_SIZE: usize = 8 * 1024 * 1024;",
      "const HEAP_SIZE: usize = 48 * 1024 * 1024;"
    ]
  ],
  "kernel/src/entry_stack.rs": [
    [
      "pub const ENTRY_STACK_PAGES: usize = 32;",
      "pub const ENTRY_STACK_PAGES: usize = 256;"
    ]
  ],
  "kernel/src/graphics/surface.rs": [
    [
      "$END",
      "\nimpl FramebufferSurface<'_> \u007b\n    pub(crate) fn work_descriptor(&self) -> FramebufferDescriptor \u007b *self.desc \u007d\n\u007d\n"
    ]
  ],
  "kernel/src/input/i8042.rs": [
    [
      "$END",
      "@work_events.rs"
    ]
  ],
  "kernel/src/input/mod.rs": [
    [
      "$END",
      "\npub(crate) use i8042::\u007bwork_acquire,work_read,work_reset\u007d;\n"
    ]
  ],
  "drivers/ps2kbd/src/mouse.rs": [
    [
      "$END",
      "\nimpl MouseDecoder \u007b pub fn work_aligned(&self)->bool \u007b self.len==0 \u007d \u007d\n"
    ]
  ],
  "drivers/ps2kbd/src/decode.rs": [
    [
      "$END",
      "\nimpl Decoder \u007b pub fn work_released(&self)->bool \u007b !self.pending_prefix() && !self.down.iter().any(|p|*p) \u007d \u007d\n"
    ]
  ],
  "drivers/ps2kbd/src/events.rs": [
    [
      "$END",
      "\nimpl ButtonLatch \u007b pub fn work_released(&self)->bool \u007b self.0==0 \u007d \u007d\n"
    ]
  ],
  "kernel/src/work_entry.rs": [
    [
      "$NEW",
      "@work_entry.rs"
    ]
  ],
  "storage/vfs/src/lib.rs": [
    [
      "        next.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| value.checked_add(1))\n            .map(Self)",
      "        next.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| value.checked_add(1))\n            .map(Self)"
    ]
  ],
  "kernel/src/percpu/bringup.rs": [
    [
      "            self.0.fetch_update(\n                Ordering::SeqCst,",
      "            self.0.try_update(\n                Ordering::SeqCst,"
    ]
  ],
  "kernel/src/sync_diag.rs": [
    [
      "                d.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| \u007b\n                    if v == u8::MAX \u007b",
      "                d.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| \u007b\n                    if v == u8::MAX \u007b"
    ],
    [
      "                d.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| \u007b\n                    if v == 0 \u007b",
      "                d.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| \u007b\n                    if v == 0 \u007b"
    ]
  ],
  "kernel/src/desktop/client_windows.rs": [
    [
      "    let epoch = NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))\n        .map_err(|_| Error::Exhausted)?;",
      "    let epoch = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))\n        .map_err(|_| Error::Exhausted)?;"
    ]
  ],
  "kernel/src/desktop/project_inspector.rs": [
    [
      "        let id=SourceId(NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |i|i.checked_add(1))\n            .map_err(|_|Error::Limit)?);",
      "        let id=SourceId(NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |i|i.checked_add(1))\n            .map_err(|_|Error::Limit)?);"
    ]
  ],
  "kernel/src/desktop/change_preview.rs": [
    [
      "        let id=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1))\n            .map_err(|_|Problem::Limit)?;",
      "        let id=NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1))\n            .map_err(|_|Problem::Limit)?;"
    ]
  ],
  "kernel/src/desktop/work_controls.rs": [
    [
      "fn serial()->Option<usize>\u007bSERIAL.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1)).ok()\u007d\n",
      "fn serial()->Option<usize>\u007bSERIAL.try_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1)).ok()\u007d\n"
    ]
  ],
  "kernel/src/desktop/work_access.rs": [
    [
      "        let serial=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|i|i.checked_add(1))\n            .map_err(|_|Fault::Transfer)?;",
      "        let serial=NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|i|i.checked_add(1))\n            .map_err(|_|Fault::Transfer)?;"
    ]
  ],
  "kernel/src/desktop/wm.rs": [
    [
      "    if SURFACE_REFUSAL_AFTER.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| \u007b\n        left.checked_sub(1)",
      "    if SURFACE_REFUSAL_AFTER.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| \u007b\n        left.checked_sub(1)"
    ]
  ],
  "tests/robot-stability/atomic_publication.rs": [
    [
      "        self.namespace = NAMESPACE.fetch_update(Ordering::Relaxed, Ordering::Relaxed,\n            |v| v.checked_add(1)).map_err(|_| Failure::Exhausted)?;",
      "        self.namespace = NAMESPACE.try_update(Ordering::Relaxed, Ordering::Relaxed,\n            |v| v.checked_add(1)).map_err(|_| Failure::Exhausted)?;"
    ]
  ],
  "kernel/src/storage/virtio_pci.rs": [
    [
      "$END",
      "@work_exact.rs"
    ]
  ]
}
PAIRS = {
  "kernel/src/main.rs": [
    "26ced7039d2dfd49eba1e9e6dd456fd3f2b5588e22605cfdf2bac84f30e16af8",
    "da21790f2abc20afd058080e390ca521c13f08c8ae8f6c0b0db0e8e8012692ac"
  ],
  "kernel/src/mm/heap.rs": [
    "5a3055d172e88735b3d313c1bf1d0716033fee430dab0a066f3402caf01111d6",
    "196d698c9878df65b1e7980314b44c54d220e41061510da80067d7e214af14d8"
  ],
  "kernel/src/entry_stack.rs": [
    "36e4d4766a97240eaf790478b33ac3686ad3ed27ddc8abfc99b9a55d8cd7966c",
    "d5258227820c1527fed3676e1fe35a9c43974000d8582e85906cbdab2dfb3bd7"
  ],
  "kernel/src/graphics/surface.rs": [
    "74c07bf9db56c07595c131ff43a1a15a91e15cd79caf4951e3eacfdb23a14eb6",
    "07cb5d55a012247f522bdb6551dd50ca9328b4f088718f5b9359b76175718d96"
  ],
  "kernel/src/input/i8042.rs": [
    "e5a1f8c0ab789b12c537e4902320b70106450c2378c056c99c32e0949c64dfec",
    "2f0857bfa124403d30430ec3db923700a1c72419160c6208b86beb1346e85c13"
  ],
  "kernel/src/input/mod.rs": [
    "91ee878e74f90d362a80e71fd0123477a358c0bda67291580f9b9b2562892945",
    "ace120820b87cf1ff325ea7863abc8611398c60cd179cc669216637f109e68ce"
  ],
  "drivers/ps2kbd/src/mouse.rs": [
    "61ef9ce283bbf38f052f64465421eaf54ac4ea455ab569558871eb15c03e3689",
    "7af5b21e203f6f6fa763692d3b2273697a5dc0e12055f145c037584ffa3dd710"
  ],
  "drivers/ps2kbd/src/decode.rs": [
    "5e624be3dd95797fdfb333611b8cfe5aae2a581ed01a437820067e3ca25bbe2f",
    "b8afa04f966da2ad84da9712e8e3b22990639ff95347b425165984895da65de1"
  ],
  "drivers/ps2kbd/src/events.rs": [
    "8c299cb5afc4bfca979fa43cbfe54001bacf10fa4dcb7da61c0d5cbe05fc0213",
    "896ddd23882bf500cce602afb42805081805b4d9e0080e02cdeb5b44620b031d"
  ],
  "kernel/src/work_entry.rs": [
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "29e40dbfd93ae0df7e45658e0291edcc063d7195cdb9558c971f78f51b8a748a"
  ],
  "storage/vfs/src/lib.rs": [
    "5556f584453e73e3f10fd274e22d765f20854224775b1b30fceaf738cede4c89",
    "d3b776fe16cef573225667f8e3b79e6748c3277d012b1b98534f4ac253fefb4a"
  ],
  "kernel/src/percpu/bringup.rs": [
    "e0241ae22cc3471a3b7bbc364ecc26761403b51cf32c287eede21266406916f1",
    "f108a5d177e5e56a6ec66e594f23b0c63de8b5105a4e153dfb0d6db916229d81"
  ],
  "kernel/src/sync_diag.rs": [
    "80115316d3b12458282efa01f7b38c5f6fd9dcbffb34b956bb16aab59523633f",
    "57c1e8703afce89377f4c11f15b83a65ba035284237476f4f881ee4831457df1"
  ],
  "kernel/src/desktop/client_windows.rs": [
    "6933aad52e35d4b61354a91f469d01828b52e89cd383d88c585859378b1479dd",
    "3e38c4c089605055607fa4296c66adf906391987c497328d9abc2b8a33736329"
  ],
  "kernel/src/desktop/project_inspector.rs": [
    "00510a147f313d9f3e25b6833500d4485ddcb1f63c73c674c21fd517ab4ac1bc",
    "018a001e5eeb9f0bb656dcb7300de4b60dd194ba865a6d6a817ece492bebff81"
  ],
  "kernel/src/desktop/change_preview.rs": [
    "f0faa5133c1042fa6ad4d5a05ac5d76f3f8d164385557f0c67bb25b71df811d7",
    "db66b1019ee4b13f84b3626fb853e7ce32a9b62e84ce01ae4dd9d6425c1a6000"
  ],
  "kernel/src/desktop/work_controls.rs": [
    "232859bf2f8e46476dddb9fe37024935d37482c4f23d3199707271a150e45920",
    "ae5445ee710df5e6ff235f30022c74e487724e73c1868690a152a87e5cc578d9"
  ],
  "kernel/src/desktop/work_access.rs": [
    "da15c4972860acca76f809c5eacca6fb064338a48dc4101b841643f6a29f0136",
    "8eddeb6c09e1413f7167c02ab7670cbb3f47eafe79742e6917963a2568a5ddb1"
  ],
  "kernel/src/desktop/wm.rs": [
    "fe116412fd9007f76e961f5c6c8d8d473653d9deff12bd706819474894d74049",
    "f18172f749c30c959c4763cd4784c1ddd4cfdfad98f9b5f037db0d0310e25916"
  ],
  "tests/robot-stability/atomic_publication.rs": [
    "cda2ea6094bebce96f8b4bfee5f4adba255569af159762e5764ec8a6d4297f16",
    "c1640f55e5ecd84813b7056fd7814278c83f20c70c4df8b378948cfa4625840e"
  ],
  "kernel/src/storage/virtio_pci.rs": [
    "56e5ad31f31355b571edc4ad1538721160e64dcb56dc802763afa74354517064",
    "cc9ba6f4d064fc402a4f4a4aafb937e4b5d3dae3a731f749777bdd20fb7ca576"
  ]
}
CARGO = {"aios_text_render":"aios-text-render","aios_ps2kbd":"aios-ps2kbd",
         "aios_storage_block":"aios-storage-block","aios_vfs":"aios-vfs",
         "decisions":"aios-decision-contracts"}


def need(cond, text):
    if not cond:
        raise RuntimeError(text)


def read(p):
    s = p.lstat()
    need(p.resolve() == p and stat.S_ISREG(s.st_mode) and s.st_nlink == 1, "file type")
    return p.read_bytes()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def pin(p):
    return sha(read(p))


def record(p, data):
    with p.open("xb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    need(read(p) == data, "record readback")


def tree(path):
    data = {}
    for p in sorted(path.rglob("*")):
        need(p.resolve()==p and not p.is_symlink(), "linked source")
        if not p.is_dir():
            data[p.relative_to(path).as_posix()] = pin(p)
    return data


def overlay(path):
    need(set(PAIRS)==set(EDITS), "delta list")
    before = tree(path)
    for key, edits in EDITS.items():
        item = path/key
        new = edits[0][0]=="$NEW"
        need(not new or not os.path.lexists(item), "new file exists")
        content = "" if new else read(item).decode()
        need(sha(content.encode())==PAIRS[key][0], "wrong baseline "+key)
        for old, change in edits:
            if change.startswith("@"):
                change = read(TEST/change[1:]).decode()
            if old in ("$END","$NEW"):
                content += change
            else:
                need(content.count(old)==1, "ambiguous patch")
                content = content.replace(old,change,1)
        need(sha(content.encode())==PAIRS[key][1], "wrong transformation "+key)
        with item.open("xb" if new else "wb") as f:
            f.write(content.encode())
        before[key] = PAIRS[key][1]
    need(before==tree(path), "unexpected source change")
    return before


def main():
    os.umask(0o077)
    need(__debug__ and sys.flags.isolated and sys.dont_write_bytecode and len(sys.argv)==1, "flags")
    env = dict(os.environ)
    need(os.geteuid()!=0 and env.get("RUNNER_ENVIRONMENT")=="github-hosted" and
         env.get("GITHUB_REPOSITORY")=="dekayrekords-oss/AIOS" and
         env.get("GITHUB_EVENT_NAME")=="workflow_dispatch" and env.get("RUNNER_OS")=="Linux"
         and env.get("CARGO_BUILD_JOBS")=="1" and env["GITHUB_WORKSPACE"]==str(ROOT), "host only")
    need(pin(TEST/"desktop_receipt.py")==env["RECEIPT_PIN"] and pin(TEST/"inputs.sha256")==PIN, "source guards")
    verify = runpy.run_path(str(TEST/"desktop_receipt.py"))["verify_source"]
    source_receipt = verify()
    need(pin(TEST/"runner.py")=="ba4c0910a310d6fcbdf226a0f4f34a0c8e02c2125ff4dd5b816316a06ed48b89", "admission guard")
    census = runpy.run_path(str(TEST/"runner.py"))["census"]
    need(not os.path.lexists("/tmp/aios-qemu-lock"), "guest lock")
    base, = TEMP.glob("virtual-*/aios-host.*")
    need(base.resolve()==base and base.is_dir() and base.stat().st_uid==os.geteuid()
         and stat.S_IMODE(base.stat().st_mode)==0o700 and read(base.parent/"location")==(
             str(base)+"\n").encode(), "base identity")
    ledger = json.loads(read(STOCK/"desktop.json"))
    need(ledger["commit"]==env["SOURCE_SHA"] and ledger["run"]==int(env["GITHUB_RUN_ID"])
         and ledger["catalog"]==PIN and ledger["classification"]=="host-only", "base ledger")
    retained = tree(STOCK)
    need(retained["base.img"]==ledger["disk"]["sha256"] and
         retained["from-fat.efi"]==ledger["efi"]["sha256"] and len(retained)==5, "base artifact")
    original = base/"revision-f/source"
    out = base/"output"
    nv = ROOT/"nv-upstream"
    nvlibs = base.parent/"nv-rust"/TARGET
    need(pin(base/"inputs.sha256")==PIN, "effective catalog")
    sp.run(["sha256sum","--check","--quiet","inputs.sha256"],cwd=base,check=True)
    temp = Path(tempfile.mkdtemp(dir=TEMP,prefix="separate-"))
    ident = temp.stat()
    need(temp.resolve()==temp and stat.S_IMODE(ident.st_mode)==0o700 and ident.st_uid==os.geteuid(), "private directory")
    census("work-prepare",temp,3072)
    old = tree(original)
    src = temp/"source"
    shutil.copytree(original,src,symlinks=True)
    need(old==tree(src), "source copy")
    # These supplementary host and bridge modules live outside the stock Cargo tree.
    support=["tests/robot-stability/atomic_publication.rs","tests/robot-stability/files_window.rs","tests/robot-stability/notes_service.rs","tests/robot-stability/archive_reader.rs","tests/robot-stability/work_owner.rs","tests/robot-stability/review_vault.rs","tests/robot-stability/work_station.rs"]
    (src/"tests/robot-stability").mkdir(parents=True,mode=0o700)
    for rel in support:
        record(src/rel,read(ROOT/rel))
    initial={**old,**{rel:pin(ROOT/rel) for rel in support}}
    need(len(initial)==len(old)+len(support) and initial==tree(src),"bridge inputs")
    bound = overlay(src)
    need({k for k in bound if bound[k]!=initial.get(k)}==set(EDITS) and set(initial)<=set(bound), "unexpected delta")
    print("WORK_OVERLAY",len(old),len(bound),len(PAIRS),flush=True)
    target = temp/"cargo"
    target.mkdir(mode=0o700)
    env.update(CARGO_TARGET_DIR=str(target),CARGO_NET_OFFLINE="true",CARGO_INCREMENTAL="0",LC_ALL="C")
    elf = src/"kernel/embedded"
    tool = out/"cargo/release/aios-mkdisk"
    inventory,notices = out/"inventory",out/"add-notices"
    nvrlib = nvlibs/"libaios_nvdriver.rlib"
    # A Cargo artifact can share a hard link with the top-level release binary.
    def binary(p):
        need(p==p.resolve() and stat.S_ISREG(p.lstat().st_mode), "binary type")
        return sha(p.read_bytes())
    pinned = {p:binary(p) for p in (tool,inventory,notices,nvrlib,*nvlibs.glob("libnv_rs_*.rlib"))}
    need(len(pinned)>=6, "driver dependencies")
    logs = {}
    def guarded():
        need(os.path.samestat(ident,temp.lstat()) and not os.path.lexists("/tmp/aios-qemu-lock"), "guard drift")
        need(all(binary(f)==h for f,h in pinned.items()), "tool drift")
    def run(label, argv, cwd=src, export=True):
        guarded()
        need(label not in logs, "duplicate step")
        census("workspace-"+label,temp,2048)
        log=temp/("step-"+label)
        with log.open("xb") as stream:
            result = sp.run(list(map(str,argv)),cwd=cwd,env=env,stdin=sp.DEVNULL,stdout=stream,stderr=sp.STDOUT)
        guarded()
        data=read(log)
        logs[label]=sha(data)
        print("WORK_STEP",label,result.returncode,logs[label],flush=True)
        if (export and data) or result.returncode:
            print(data.decode(errors="replace")[-12000:],flush=True)
        need(result.returncode==0, "failed "+label)
        return data
    def mapped():
        return ["--remap-path-prefix="+str(p)+"=/aios" for p in (src,ROOT,temp)]
    def deps(p):
        return ["-L","dependency="+str(p)]
    def ext(name,p):
        pinned[p]=binary(p)
        return ["--extern",name+"="+str(p)]
    owner_tests=["full_order_and_terminal_drain","no_unrendered_input","bounded_reads_and_claims",
                 "failure_during_repaint","no_work_after_clock_fault"]
    def libs(place, tag, flags, cargo=None):
        place.mkdir(mode=0o700)
        externs=deps(place)
        if cargo:
            for folder in sorted({p.parent for p in cargo.values()}):
                externs+=deps(folder)
        for name,source,define in MODS:
            if cargo and name in CARGO:
                p=cargo[name]
            else:
                p=place/("lib"+name+".rlib")
                need(not os.path.lexists(p), "output already exists")
                run(tag+"-"+name,["rustc","+1.100.0","--edition=2021","-Dwarnings","--crate-name",name,
                    "--crate-type=rlib",*flags,*mapped(),*externs,*define,src/source,"-o",p])
            externs+=ext(name,p)
        return externs
    for mode,flags in [("checked",["-Cdebug-assertions=yes","-Coverflow-checks=yes"]),
                       ("optimized",["-O","-Cdebug-assertions=no"])]:
        externs=libs(temp/mode,mode,flags)
        exe=temp/("owner-"+mode)
        run("compile-"+mode,["rustc","+1.100.0","--edition=2021","-Dwarnings","--test",*flags,*mapped(),
                             *externs,TEST/"workspace_owner.rs","-o",exe])
        pinned[exe]=binary(exe)
        log=run("owner-"+mode,[exe,"--test-threads=1","--show-output"]).decode()
        need(sorted(re.findall(r"^test (\w+) \.\.\. ok$",log,re.M))==sorted(owner_tests)
             and log.count("test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;")==1
             and log.splitlines().count("WORK_OWNER exits=1 held_accept_refused=1 after_exit_unread=1 cleared=1")==1,
             "owner evidence")
    need(verify()==source_receipt and old==tree(original) and tree(src)==bound, "before compilation")
    cargo_flags=["--locked","--offline","--release","--target",TARGET]
    packages=[a for package in CARGO.values() for a in ("-p",package)]
    result=run("dependencies",["cargo","+1.100.0","build","--message-format=json-render-diagnostics",
                               *cargo_flags,*packages],export=False)
    # Read the actual output of each selected package. Cargo may choose a
    # target-specific library name, suffix hash or build directory.
    artifacts={}
    finished=0
    libraries={str(src/path):name for name,path,_ in MODS if name in CARGO}
    for line in result.splitlines():
        if not line.lstrip().startswith(bytes([123])):
            continue
        event=json.loads(line)
        if event["reason"]=="build-finished":
            need(event["success"] is True,"incomplete Cargo build")
            finished+=1
        if event["reason"]!="compiler-artifact":
            continue
        unit=event["target"]
        name=libraries.get(unit["src_path"])
        print("WORK_UNIT",unit["name"],unit["kind"],event["profile"]["opt_level"],
              [Path(s).name for s in event["filenames"]],flush=True)
        need(name in CARGO and name not in artifacts,"non-unique library target")
        manifest=Path(unit["src_path"]).parent.parent/"Cargo.toml"
        need(event["manifest_path"]==str(manifest) and unit["name"]==CARGO[name].replace("-","_")
             and unit["kind"]==["lib"] and not event["profile"]["test"]
             and event["profile"]["opt_level"]=="3","unexpected cargo library "+name)
        paths=[Path(s)for s in event["filenames"]if s.endswith(".rlib")]
        need(len(paths)==1,"missing archive for "+name)
        lib=paths[0]
        need(lib.is_absolute() and lib==lib.resolve() and lib.is_relative_to(target/TARGET/"release")
             and stat.S_ISREG(lib.lstat().st_mode) and lib.stat().st_size>0,"unbound "+name)
        artifacts[name]=lib
        print("WORK_LIBRARY",name,lib.name,binary(lib),flush=True)
    need(finished==1 and artifacts.keys()==CARGO.keys() and len(set(artifacts.values()))==5,"incomplete dependencies")
    ulibs=temp/"bridge"
    libs(ulibs,"efi",["--target",TARGET,"-Cpanic=abort","-Copt-level=2","-Cembed-bitcode=yes"],artifacts)
    direct=deps(nvlibs)+ext("aios_nvdriver",nvrlib)+deps(ulibs)
    # The four imports are themselves consumers of Cargo libraries. Keep
    # exactly the same transitive search roots in the final compiler.
    for folder in sorted({p.parent for p in artifacts.values()}):
        direct+=deps(folder)
    for name in ("work_shell","desktop_apps","work_owner","work_path","work_runtime","work_station"):
        direct+=ext(name,ulibs/("lib"+name+".rlib"))
    need(len(MODS)==18 and len(PAIRS)==21,"library and overlay count")
    kernel_log=run("kernel",["cargo","+1.100.0","rustc",*cargo_flags,"-p","aios-kernel","--bin","aios-kernel",
          "--","--cfg","aios_nvdriver","--check-cfg=cfg(aios_nvdriver)",*direct,*mapped()])
    efi=target/TARGET/"release/aios-kernel.efi"
    fw=efi.read_bytes()
    need(fw.startswith(b"MZ") and fw!=read(STOCK/"from-fat.efi"), "separate firmware")
    for marker in [b"NVDriver v0.4.0",b"84225abe7d4097cf51fb43c7fbe33441f9d38603",b"621.73.03",
                   b"[WORKSPACE] BEGIN v1",b"[WORKSPACE] READY v1",b"[WORKSPACE] END outcome=",
                   b"opt/meow.workspace",b"Your workspace",b"Field-notes.txt"]:
        need(marker in fw,"missing link evidence "+marker.decode())
    pinned[efi]=binary(efi)
    report=run("inventory",[inventory,"--image",efi])
    need(("EMBED_VERIFIED programs=34 image_bytes="+str(len(fw))).encode() in report.splitlines(), "inventory")
    need(len(ledger["embedded"])==34 and {p.name for p in elf.iterdir()}==set(ledger["embedded"]), "program set")
    for k,v in ledger["embedded"].items():
        body=read(elf/k)
        need(body.startswith(b"\x7fELF") and sha(body)==v["sha256"] and len(body)==v["size"] and body in fw, "embedding "+k)
    licenses=[out/"DRIVER.TXT",nv/"LICENSE",nv/"NOTICE.txt",*sorted((nv/"licenses").glob("*.txt"))]
    need(len(licenses)>=4, "missing notices")
    disk=temp/"workspace.img"
    for i,destination in enumerate((disk,temp/"second.img")):
        need(not os.path.lexists(destination), "existing media")
        run("format"+str(i),[tool,destination,efi])
        run("notices"+str(i),[notices,destination,*licenses])
        need(stat.S_IMODE(destination.stat().st_mode)==0o600 and destination.stat().st_size==50331648
             and pin(destination)==pin(disk), "second disk")
    for i,p in enumerate(licenses):
        need(sp.check_output(["mtype","-i",disk,"::/NVDRIVER/"+p.name],env=env)==read(p),"driver file")
    need(sp.check_output(["mtype","-i",disk,"::/EFI/BOOT/BOOTX64.EFI"],env=env)==fw, "firmware readback")
    guarded()
    need(verify()==source_receipt and old==tree(original) and bound==tree(src) and retained==tree(STOCK), "source or baseline drift")
    sp.run(["sha256sum","--check","--quiet","inputs.sha256"],cwd=base,check=True)
    statement=dict(schema=1,source=env["SOURCE_SHA"],ref=env["GITHUB_REF_NAME"],run=int(env["GITHUB_RUN_ID"]),
        attempt=int(env["GITHUB_RUN_ATTEMPT"]),catalog=PIN,boot=False,hardware=False,mode="workspace-v1+project-v1",
        heap_mib=48,bsp_pages=256,profiles=2,tests=10,embedded=ledger["embedded"],stock=retained,
        patches=PAIRS,steps=logs,disk=pin(disk),efi=sha(fw),size=len(fw),kernel=sha(kernel_log),
        evidence="host-only",notices={p.name:pin(p) for p in licenses},
        before=sha(json.dumps(old,sort_keys=True).encode()),after=sha(json.dumps(bound,sort_keys=True).encode()))
    manifest=json.dumps(statement,sort_keys=True,indent=2).encode()+b"\n"
    record(STOCK/"workspace.img",read(disk))
    record(STOCK/"workspace.efi",fw)
    record(STOCK/"workspace.json",manifest)
    record(STOCK/"workspace-kernel.log",kernel_log)
    print("WORK_IMAGE",sha(manifest),pin(disk),sha(fw),len(fw),len(logs),"host-only",flush=True)


if __name__=="__main__":
    main()
