# Draw, save and reopen

The host work profile can call Desk::enable_drawings before opening Canvas. Existing sessions remain scratch-only unless opted in. No firmware or default startup change is involved.

1. Press Alt 3. Use the arrow keys and Space, or draw with the pointer. The grid has 64 columns and 32 rows. The corner at the upper left is column one, row one.
2. Press Ctrl S. The trusted host receives a Create request. It must pick a new file and return a grant via Desk::finish. This host experiment uses a test broker for name entry. A general save dialog is still required. Use a 1–24 character ASCII stem beginning with a letter or digit. Subsequent characters can also be underscores or hyphens. Append .pbm.
3. Check the name on the drawing. Escape cancels. Ctrl Enter creates only after the visible confirmation was transferred and the grant rechecked. Replacement is disabled, including for the last opened name. Keep the previous file. Create another name for a revision. Closing with unsaved changes requires its own separate discard choice.
4. From a fresh workspace with the drawing closed, select the file in Files and approve the read. Only an exact selection and current revision can open it. The terminal newline is required. Labels or file types never grant access.

## File profile

The [Plain PBM specification](https://netpbm.sourceforge.net/doc/pbm.html) defines the interchange format. This reader accepts a deliberately small subset. The first two LF-terminated lines are P1 and 64 32. Each of the next 32 lines has exactly 64 ASCII digits and an LF. A one is a mark and a zero is the background. Only the mark grid is exported. The selection cursor and theme are excluded. Total length is 2,089 bytes. No comments, alternate whitespace, colour, trailing data, or general-purpose image decoding. The runner independently checks the pixel positions without using the export routine.

## Limits

This prototype uses an ordinary-memory block model. A failure during publication means the write status is uncertain. Abandon the detached service, remount a fresh image and inspect the chosen name before saving again. There is no background autosave. An unsaved sketch is volatile if the workspace crashes. The tests cover cold remounts of synthetic media and interrupted writes. Production storage, physical devices and boot-time integration require separate evidence.
