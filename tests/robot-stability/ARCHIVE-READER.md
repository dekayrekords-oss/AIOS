# Project reader • host evaluation 1

Pick Project.zip in the Files window and confirm the selected read. The test broker hands the grant to Viewer. Move with Up, Down, Home and End. Enter opens a preview, Tab returns to the tree, Left and Right move through a long line, and lower-case n and p cycle through function lines in a Rust source. Escape closes the view. A lost input batch prompts a retry.

The function list is a text aid. It matches trimmed fn and pub fn at the beginning of a line, including examples inside comments with that shape. It does not resolve names, interpret macros, build code or prove that a definition exists. The client never extracts, executes, signs or installs a file. Reading is the only granted file operation. Every turn obtains fresh bytes for the same selected file and revision. On an ordinary grant withdrawal the next broker turn closes the surface. The broker must schedule that turn and send the changed frame. Earlier copies of pixels or report text cannot be recalled. Loss of the endpoint requires server-side teardown.

## Interoperable subset

* A single disk, at most 3,584 bytes in all, zero to twelve stored members, ordinary little-endian ZIP records. Version made by Unix 2.0, version required 2.0, flags and method zero, no comments, descriptors, extensions, links, metadata blocks, compression, Zip64, encryption, split media or indirection. External attributes are one of 100644, 100600 or 600 octal in the upper word and zero in the lower word. The last form is the writer's permissions-only default. Time fields must match and are otherwise ignored.
* Consecutive records starting at zero in directory order. The directory and trailer fill the remainder exactly. Require equal names, flags, sizes, version, times, CRC and offsets. CRC detects accidental damage and does not authenticate a publisher.
* Relative names, 1 to 64 ASCII bytes, one to four components starting with an alphanumeric, then alphanumerics, dash, dot or underscore, with no terminal dot. No duplicate or file/directory collision under ASCII case folding. File names are display labels only.
* Text preview requires a lower-case .rs, .md, .txt or .toml suffix, printable ASCII and LF. Other entries are listed without contents. No Markdown interpretation, hyperlinks, escape sequences, UTF-8 shaping, editing, disk recovery or archive creation.

The workflow creates deterministic benign input with Python zipfile, checks it with that library, then exercises the independent Rust reader on the host. The test output is a software-composed surface and a semantic report. It has no boot-time launcher, protected process or system-wide file association.
