# MEOW OS desktop in QEMU

The default EFI opens Files. With no service selectors the workspace is temporary.
The project volume and the assistant are independent opt-ins. Both use the same
Rust desktop, keyboard path and compositor.

## Save a project

Build the host helper with `cargo build --release --locked -p work_project --example meow_volume`.
In a new private directory choose a nonzero 32-character lowercase hexadecimal
label. Set `LABEL` to that value and `VOLUME` to the absolute path of the
built `release/examples/meow_volume` executable. Run the first line **once**.

```sh
"$VOLUME" init project.raw "$LABEL"
"$VOLUME" check project.raw "$LABEL"
```

The helper creates a new file exclusively. It never overwrites an existing
volume. Preserve the label with the image. Back up the image only when the
VM is stopped. Checksums and the label detect mixups and corruption. They
provide no encryption or authentication.

Use a private UEFI variable store, a read-only firmware image, a temporary
IDE boot image with snapshot enabled, TCG and no guest network. Add these
arguments to the QEMU command in that directory, leaving snapshots off the
project disk. Never pass through a host device or attach a second block
controller. The dedicated QEMU virtio block device must support flush.

```sh
-drive if=none,id=project,format=raw,file=project.raw,cache=writeback \
-device virtio-blk-pci,disable-legacy=on,addr=0x5,drive=project \
-fw_cfg name=opt/meow.workspace,string=project-v1-"$LABEL"
```

Press **Alt+2** for Notes, type, press **Ctrl+S**, enter a short base name
and confirm with **Ctrl+Enter**. Wait for the verified save message. After
a cold boot with the same image and label, select the file in Files, press
**Enter**, then **Ctrl+Enter**. The volume has eight file slots and one
draft slot. This format supports MEOW project files, including text and
Canvas drawings. It does not mount a general host filesystem. A clean
**Ctrl+Q**, **Ctrl+Enter** leaves a mounted session parked. Quit QEMU to
release the disk. A failed mount never triggers an automatic format.

## Ask the local model

The optional model runs as a CPU process on the same host as QEMU. No
network inference or API key is involved. Use a private operating-system
account and directory. The guest sends only the prompt submitted from the
panel. The companion has no project API, command interpreter or action
channel. Treat the host, socket and chosen model as trusted. The host
account can access its own files.

Build with `cargo build --release --locked -p aios-gguf --example meow_companion`.
Use [Qwen2.5 0.5B Instruct Q8_0](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/9217f5db79a29953eb74d5343926648285ec7e67/qwen2.5-0.5b-instruct-q8_0.gguf)
under its [model license](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF).
Verify the exact 675710816-byte model before starting it. The CI workflow
checks SHA-256 `ca59ca7f13d0e15a8cfa77bd17e65d24f6844b554a7b6c12e07a5f89ff76844e`. The model
is separate from the EFI and source tree.

Keep the original serial log as the first UART and add a second UART in
the same private directory, with QEMU initially paused.

```sh
-S -chardev socket,id=chat,path=chat.sock,server=on,wait=off \
-serial chardev:chat -fw_cfg name=opt/aios.assistant,string=local-v1
```

Run `meow_companion model.gguf chat.sock` on the host, wait for
`MEOW_MODEL_READY`, then resume QEMU with QMP `cont`.
Press **Alt+5**, **Enter**, then **Ctrl+Enter** to grant permission for
the current session. Press **Alt+A** to compose a question and **Enter**
to send it. **Esc** closes the panel and cancels a pending request.
The worker treats each question separately. Prompts accept up to 192
printable ASCII bytes. The answer is capped at 48 generated tokens and
768 printable bytes. Small models can give wrong or incomplete answers.
A lost heartbeat revokes permission. A fresh boot starts with AI off.

## Reproducible checks

The public GitHub workflow runs the stock boot regression, the store
interruption tests, the admission, UI and wire tests, and the QEMU sequence
in `tests/robot-stability/meow_connected.py`. Only synthetic CI fixtures and
screenshots go into the job log. The guest has no NIC, KVM, host mounts or
physical devices. Test disk images and inference weights stay in the
runner's private temporary area.
