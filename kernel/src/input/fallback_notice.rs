//! One bounded fallback summary retained until a complete presentation.
use aios_ps2kbd::LineEdit;
use aios_text_render::TextTerminal;

const MAX_BYTES: usize = 160;

pub(super) struct Notice {
    bytes: [u8; MAX_BYTES],
    len: usize,
    prepared: bool,
    acknowledged: bool,
}

impl Notice {
    pub(super) const fn new() -> Self {
        Self { bytes: [0; MAX_BYTES], len: 0, prepared: false, acknowledged: false }
    }

    fn append(&mut self, text: &str) {
        for byte in text.bytes() {
            if self.len == MAX_BYTES - 1 { break; }
            self.bytes[self.len] = if byte.is_ascii_graphic() || byte == b' ' { byte } else { b'?' };
            self.len += 1;
        }
    }

    pub(super) fn prepare<const C: usize, const R: usize>(
        &mut self,
        term: &mut TextTerminal<C, R>,
        edit: &mut LineEdit<C, R>,
        reason: Option<&str>,
    ) {
        if self.prepared { return; }
        self.append("[DESKTOP] ");
        self.append(reason.unwrap_or("no desktop session this boot"));
        self.append("; serial console only");
        self.bytes[self.len] = b'\n';
        self.len += 1;
        term.set_colors(11, 0);
        for &byte in &self.bytes[..self.len] {
            edit.write_output(term, byte);
        }
        self.prepared = true;
    }

    pub(super) fn pending(&self) -> bool {
        self.prepared && !self.acknowledged
    }

    pub(super) fn acknowledge(&mut self, transferred: usize, expected: Option<usize>) {
        if self.pending() && expected.is_some_and(|pixels| pixels != 0 && pixels == transferred) {
            self.acknowledged = true;
        }
    }
}
