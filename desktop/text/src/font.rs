//! An original 8x8 bitmap font for printable ASCII.
//!
//! ## Provenance and licence
//!
//! This font is **original to this patch**. It was hand-authored here as the
//! ASCII art in [`GLYPH_ART`] and is not derived from, copied out of, or
//! converted from any third-party font file, ROM dump or crate. It is
//! therefore covered by the workspace licence (`MIT`, see the root
//! `Cargo.toml`), and no third-party notice is required or implied.
//!
//! Because the shapes are stored as art rather than as an opaque byte table,
//! the licence claim is checkable by reading the file: every glyph is five
//! columns of `#`/`.` per row, eight rows per glyph, in code-point order from
//! U+0020. [`tests::the_art_is_well_formed`] enforces exactly that, and
//! [`tests::a_few_glyphs_have_their_expected_pixels`] pins a handful of
//! individual pixels so a careless edit to a shape is caught rather than
//! silently changing what the console draws.
//!
//! ## Layout
//!
//! * a glyph cell is [`GLYPH_W`] x [`GLYPH_H`] = 8x8;
//! * the ink of a shape lives in columns 0..5 and rows 0..8 (row 7 is used by
//!   descenders and by `_`);
//! * row bit `i` (bit 0 = leftmost) is set when column `i` is ink, which is
//!   the same orientation a packed framebuffer row uses;
//! * a character with no entry — anything outside U+0020..=U+007E, and every
//!   control character — is drawn as [`FALLBACK_GLYPH`], a hollow box, so
//!   "unsupported" is visible on screen rather than silent.

/// Glyph cell width in pixels.
pub const GLYPH_W: usize = 8;
/// Glyph cell height in pixels.
pub const GLYPH_H: usize = 8;

/// First code point with a glyph (space).
pub const FIRST_CHAR: u32 = 0x20;
/// Last code point with a glyph (tilde).
pub const LAST_CHAR: u32 = 0x7E;

/// What an unsupported character draws as: a hollow box, 5x7.
pub const FALLBACK_GLYPH: [u8; GLYPH_H] = [
    0b0001_1111,
    0b0001_0001,
    0b0001_0001,
    0b0001_0001,
    0b0001_0001,
    0b0001_0001,
    0b0001_1111,
    0b0000_0000,
];

/// One `#`-and-`.` art row to a packed row byte.
///
/// Bit `i` is set when column `i` is `#`, so bit 0 is the leftmost column.
/// Columns past the art's width, and rows past the art's height, are zero.
const fn art_row(row: &str) -> u8 {
    let bytes = row.as_bytes();
    let mut acc = 0u8;
    let mut i = 0;
    while i < bytes.len() && i < GLYPH_W {
        if bytes[i] == b'#' {
            acc |= 1u8 << i;
        }
        i += 1;
    }
    acc
}

/// Build the packed table from the art at compile time.
const fn build_font() -> [[u8; GLYPH_H]; (LAST_CHAR - FIRST_CHAR + 1) as usize] {
    let mut out = [[0u8; GLYPH_H]; (LAST_CHAR - FIRST_CHAR + 1) as usize];
    let mut g = 0;
    while g < GLYPH_ART.len() {
        let mut r = 0;
        while r < GLYPH_H {
            out[g][r] = art_row(GLYPH_ART[g][r]);
            r += 1;
        }
        g += 1;
    }
    out
}

/// The packed glyphs, in code-point order from [`FIRST_CHAR`].
///
/// A `static`, not a `const`, so [`glyph`] can hand out a `&'static` reference
/// without a temporary being created per call. It is immutable, so there is no
/// global *mutable* state here.
pub static FONT8X8: [[u8; GLYPH_H]; (LAST_CHAR - FIRST_CHAR + 1) as usize] = build_font();

/// The packed glyph for `c`, or `None` when `c` has no entry.
///
/// Callers that must draw *something* use `glyph(c).unwrap_or(&FALLBACK_GLYPH)`.
pub fn glyph(c: char) -> Option<&'static [u8; GLYPH_H]> {
    let u = c as u32;
    if !(FIRST_CHAR..=LAST_CHAR).contains(&u) {
        return None;
    }
    Some(&FONT8X8[(u - FIRST_CHAR) as usize])
}

/// The glyph actually drawn for `c`: its own, or the fallback.
pub fn glyph_or_fallback(c: char) -> &'static [u8; GLYPH_H] {
    glyph(c).unwrap_or(&FALLBACK_GLYPH)
}

/// The 95 glyphs, U+0020..=U+007E, as 5-column ASCII art.
///
/// Each entry is eight rows of five columns; `#` is ink and `.` is paper.
#[rustfmt::skip]
pub const GLYPH_ART: [[&str; GLYPH_H]; 95] = [
    // 0x20 ' '
    [".....", ".....", ".....", ".....", ".....", ".....", ".....", "....."],
    // 0x21 '!'
    ["..#..", "..#..", "..#..", "..#..", "..#..", ".....", "..#..", "....."],
    // 0x22 '"'
    [".#.#.", ".#.#.", ".....", ".....", ".....", ".....", ".....", "....."],
    // 0x23 '#'
    [".#.#.", ".#.#.", "#####", ".#.#.", "#####", ".#.#.", ".#.#.", "....."],
    // 0x24 '$'
    ["..#..", ".####", "#.#..", ".###.", "..#.#", "####.", "..#..", "....."],
    // 0x25 '%'
    ["##..#", "##..#", "...#.", "..#..", ".#...", "#..##", "#..##", "....."],
    // 0x26 '&'
    [".##..", "#..#.", "#.#..", ".#...", "#.#.#", "#..#.", ".##.#", "....."],
    // 0x27 '\''
    ["..#..", "..#..", ".....", ".....", ".....", ".....", ".....", "....."],
    // 0x28 '('
    ["...#.", "..#..", ".#...", ".#...", ".#...", "..#..", "...#.", "....."],
    // 0x29 ')'
    [".#...", "..#..", "...#.", "...#.", "...#.", "..#..", ".#...", "....."],
    // 0x2A '*'
    [".....", "..#..", "#.#.#", ".###.", "#.#.#", "..#..", ".....", "....."],
    // 0x2B '+'
    [".....", "..#..", "..#..", "#####", "..#..", "..#..", ".....", "....."],
    // 0x2C ','
    [".....", ".....", ".....", ".....", ".....", "..##.", "..#..", ".#..."],
    // 0x2D '-'
    [".....", ".....", ".....", "#####", ".....", ".....", ".....", "....."],
    // 0x2E '.'
    [".....", ".....", ".....", ".....", ".....", "..##.", "..##.", "....."],
    // 0x2F '/'
    ["....#", "...#.", "...#.", "..#..", ".#...", ".#...", "#....", "....."],
    // 0x30 '0'
    [".###.", "#...#", "#..##", "#.#.#", "##..#", "#...#", ".###.", "....."],
    // 0x31 '1'
    ["..#..", ".##..", "..#..", "..#..", "..#..", "..#..", ".###.", "....."],
    // 0x32 '2'
    [".###.", "#...#", "....#", "...#.", "..#..", ".#...", "#####", "....."],
    // 0x33 '3'
    ["#####", "...#.", "..#..", "...#.", "....#", "#...#", ".###.", "....."],
    // 0x34 '4'
    ["...#.", "..##.", ".#.#.", "#..#.", "#####", "...#.", "...#.", "....."],
    // 0x35 '5'
    ["#####", "#....", "####.", "....#", "....#", "#...#", ".###.", "....."],
    // 0x36 '6'
    ["..##.", ".#...", "#....", "####.", "#...#", "#...#", ".###.", "....."],
    // 0x37 '7'
    ["#####", "....#", "...#.", "..#..", ".#...", ".#...", ".#...", "....."],
    // 0x38 '8'
    [".###.", "#...#", "#...#", ".###.", "#...#", "#...#", ".###.", "....."],
    // 0x39 '9'
    [".###.", "#...#", "#...#", ".####", "....#", "...#.", ".##..", "....."],
    // 0x3A ':'
    [".....", "..##.", "..##.", ".....", "..##.", "..##.", ".....", "....."],
    // 0x3B ';'
    [".....", "..##.", "..##.", ".....", "..##.", "..#..", ".#...", "....."],
    // 0x3C '<'
    ["...#.", "..#..", ".#...", "#....", ".#...", "..#..", "...#.", "....."],
    // 0x3D '='
    [".....", ".....", "#####", ".....", "#####", ".....", ".....", "....."],
    // 0x3E '>'
    [".#...", "..#..", "...#.", "....#", "...#.", "..#..", ".#...", "....."],
    // 0x3F '?'
    [".###.", "#...#", "....#", "...#.", "..#..", ".....", "..#..", "....."],
    // 0x40 '@'
    [".###.", "#...#", "#.###", "#.#.#", "#.###", "#....", ".###.", "....."],
    // 0x41 'A'
    ["..#..", ".#.#.", "#...#", "#...#", "#####", "#...#", "#...#", "....."],
    // 0x42 'B'
    ["####.", "#...#", "#...#", "####.", "#...#", "#...#", "####.", "....."],
    // 0x43 'C'
    [".###.", "#...#", "#....", "#....", "#....", "#...#", ".###.", "....."],
    // 0x44 'D'
    ["###..", "#..#.", "#...#", "#...#", "#...#", "#..#.", "###..", "....."],
    // 0x45 'E'
    ["#####", "#....", "#....", "####.", "#....", "#....", "#####", "....."],
    // 0x46 'F'
    ["#####", "#....", "#....", "####.", "#....", "#....", "#....", "....."],
    // 0x47 'G'
    [".###.", "#...#", "#....", "#.###", "#...#", "#...#", ".###.", "....."],
    // 0x48 'H'
    ["#...#", "#...#", "#...#", "#####", "#...#", "#...#", "#...#", "....."],
    // 0x49 'I'
    [".###.", "..#..", "..#..", "..#..", "..#..", "..#..", ".###.", "....."],
    // 0x4A 'J'
    ["..###", "...#.", "...#.", "...#.", "...#.", "#..#.", ".##..", "....."],
    // 0x4B 'K'
    ["#...#", "#..#.", "#.#..", "##...", "#.#..", "#..#.", "#...#", "....."],
    // 0x4C 'L'
    ["#....", "#....", "#....", "#....", "#....", "#....", "#####", "....."],
    // 0x4D 'M'
    ["#...#", "##.##", "#.#.#", "#.#.#", "#...#", "#...#", "#...#", "....."],
    // 0x4E 'N'
    ["#...#", "##..#", "#.#.#", "#..##", "#...#", "#...#", "#...#", "....."],
    // 0x4F 'O'
    [".###.", "#...#", "#...#", "#...#", "#...#", "#...#", ".###.", "....."],
    // 0x50 'P'
    ["####.", "#...#", "#...#", "####.", "#....", "#....", "#....", "....."],
    // 0x51 'Q'
    [".###.", "#...#", "#...#", "#...#", "#.#.#", "#..#.", ".##.#", "....."],
    // 0x52 'R'
    ["####.", "#...#", "#...#", "####.", "#.#..", "#..#.", "#...#", "....."],
    // 0x53 'S'
    [".####", "#....", "#....", ".###.", "....#", "....#", "####.", "....."],
    // 0x54 'T'
    ["#####", "..#..", "..#..", "..#..", "..#..", "..#..", "..#..", "....."],
    // 0x55 'U'
    ["#...#", "#...#", "#...#", "#...#", "#...#", "#...#", ".###.", "....."],
    // 0x56 'V'
    ["#...#", "#...#", "#...#", "#...#", "#...#", ".#.#.", "..#..", "....."],
    // 0x57 'W'
    ["#...#", "#...#", "#...#", "#.#.#", "#.#.#", "##.##", "#...#", "....."],
    // 0x58 'X'
    ["#...#", "#...#", ".#.#.", "..#..", ".#.#.", "#...#", "#...#", "....."],
    // 0x59 'Y'
    ["#...#", "#...#", ".#.#.", "..#..", "..#..", "..#..", "..#..", "....."],
    // 0x5A 'Z'
    ["#####", "....#", "...#.", "..#..", ".#...", "#....", "#####", "....."],
    // 0x5B '['
    [".###.", ".#...", ".#...", ".#...", ".#...", ".#...", ".###.", "....."],
    // 0x5C '\\'
    ["#....", ".#...", ".#...", "..#..", "...#.", "...#.", "....#", "....."],
    // 0x5D ']'
    [".###.", "...#.", "...#.", "...#.", "...#.", "...#.", ".###.", "....."],
    // 0x5E '^'
    ["..#..", ".#.#.", "#...#", ".....", ".....", ".....", ".....", "....."],
    // 0x5F '_'
    [".....", ".....", ".....", ".....", ".....", ".....", ".....", "#####"],
    // 0x60 '`'
    [".#...", "..#..", ".....", ".....", ".....", ".....", ".....", "....."],
    // 0x61 'a'
    [".....", ".....", ".###.", "....#", ".####", "#...#", ".####", "....."],
    // 0x62 'b'
    ["#....", "#....", "####.", "#...#", "#...#", "#...#", "####.", "....."],
    // 0x63 'c'
    [".....", ".....", ".###.", "#...#", "#....", "#...#", ".###.", "....."],
    // 0x64 'd'
    ["....#", "....#", ".####", "#...#", "#...#", "#...#", ".####", "....."],
    // 0x65 'e'
    [".....", ".....", ".###.", "#...#", "#####", "#....", ".###.", "....."],
    // 0x66 'f'
    ["..##.", ".#...", ".#...", "####.", ".#...", ".#...", ".#...", "....."],
    // 0x67 'g'
    [".....", ".###.", "#...#", "#...#", ".####", "....#", "#...#", ".###."],
    // 0x68 'h'
    ["#....", "#....", "####.", "#...#", "#...#", "#...#", "#...#", "....."],
    // 0x69 'i'
    ["..#..", ".....", ".##..", "..#..", "..#..", "..#..", ".###.", "....."],
    // 0x6A 'j'
    ["...#.", ".....", "..##.", "...#.", "...#.", "...#.", "#..#.", ".##.."],
    // 0x6B 'k'
    ["#....", "#....", "#..#.", "#.#..", "##...", "#.#..", "#..#.", "....."],
    // 0x6C 'l'
    [".##..", "..#..", "..#..", "..#..", "..#..", "..#..", ".###.", "....."],
    // 0x6D 'm'
    [".....", ".....", "##.#.", "#.#.#", "#.#.#", "#.#.#", "#.#.#", "....."],
    // 0x6E 'n'
    [".....", ".....", "####.", "#...#", "#...#", "#...#", "#...#", "....."],
    // 0x6F 'o'
    [".....", ".....", ".###.", "#...#", "#...#", "#...#", ".###.", "....."],
    // 0x70 'p'
    [".....", "####.", "#...#", "#...#", "####.", "#....", "#....", "#...."],
    // 0x71 'q'
    [".....", ".####", "#...#", "#...#", ".####", "....#", "....#", "....#"],
    // 0x72 'r'
    [".....", ".....", "#.##.", "##...", "#....", "#....", "#....", "....."],
    // 0x73 's'
    [".....", ".....", ".####", "#....", ".###.", "....#", "####.", "....."],
    // 0x74 't'
    [".#...", ".#...", "####.", ".#...", ".#...", ".#..#", "..##.", "....."],
    // 0x75 'u'
    [".....", ".....", "#...#", "#...#", "#...#", "#...#", ".####", "....."],
    // 0x76 'v'
    [".....", ".....", "#...#", "#...#", "#...#", ".#.#.", "..#..", "....."],
    // 0x77 'w'
    [".....", ".....", "#...#", "#...#", "#.#.#", "#.#.#", ".#.#.", "....."],
    // 0x78 'x'
    [".....", ".....", "#...#", ".#.#.", "..#..", ".#.#.", "#...#", "....."],
    // 0x79 'y'
    [".....", "#...#", "#...#", "#...#", ".####", "....#", "#...#", ".###."],
    // 0x7A 'z'
    [".....", ".....", "#####", "...#.", "..#..", ".#...", "#####", "....."],
    // 0x7B '{'
    ["...##", "..#..", "..#..", ".#...", "..#..", "..#..", "...##", "....."],
    // 0x7C '|'
    ["..#..", "..#..", "..#..", "..#..", "..#..", "..#..", "..#..", "....."],
    // 0x7D '}'
    ["##...", "..#..", "..#..", "...#.", "..#..", "..#..", "##...", "....."],
    // 0x7E '~'
    [".....", ".....", ".#..#", "#.#.#", "#..#.", ".....", ".....", "....."],
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The table's shape is enforced by its type; the art's shape is not.
    #[test]
    fn the_art_is_well_formed() {
        assert_eq!(
            GLYPH_ART.len(),
            95,
            "one glyph per printable ASCII code point"
        );
        for (i, glyph) in GLYPH_ART.iter().enumerate() {
            let c = char::from_u32(FIRST_CHAR + i as u32).unwrap();
            for (row, line) in glyph.iter().enumerate() {
                assert_eq!(
                    line.len(),
                    5,
                    "glyph {:#04x} {c:?} row {row} is {} columns, not 5",
                    c as u32,
                    line.len()
                );
                assert!(
                    line.bytes().all(|b| b == b'#' || b == b'.'),
                    "glyph {c:?} row {row} uses a character other than '#' or '.'"
                );
            }
        }
    }

    /// A few individual pixels, so an edit that changes a shape is caught.
    #[test]
    fn a_few_glyphs_have_their_expected_pixels() {
        // Space is blank.
        assert!(glyph(' ').unwrap().iter().all(|r| *r == 0));

        // 'A': the apex is a single pixel in column 2 of row 0; row 4 is the
        // full five-column crossbar.
        let a = glyph('A').unwrap();
        assert_eq!(a[0], 0b0_0100, "'A' apex");
        assert_eq!(a[4], 0b1_1111, "'A' crossbar");
        assert_eq!(a[1], 0b0_1010, "'A' shoulders");

        // '_' is ink on the bottom row only.
        let u = glyph('_').unwrap();
        assert_eq!(u[0], 0, "'_' row 0");
        assert_eq!(u[7], 0b1_1111, "'_' row 7");

        // '.' sits in the lower half.
        let dot = glyph('.').unwrap();
        assert_eq!(dot[6], 0b0_1100, "'.' bottom");
        assert_eq!(dot[0], 0, "'.' top is empty");

        // '|' is a full-height stem in column 2.
        assert!(glyph('|').unwrap()[..7].iter().all(|r| *r == 0b0_0100));
    }

    /// The lookup covers exactly U+0020..=U+007E and refuses everything else.
    #[test]
    fn the_lookup_range_is_exact() {
        assert!(glyph(' ').is_some());
        assert!(glyph('~').is_some());
        assert!(glyph('\u{1F}').is_none(), "control chars are unsupported");
        assert!(glyph('\u{7F}').is_none(), "DEL is unsupported");
        assert!(glyph('é').is_none(), "non-ASCII is unsupported");
        assert!(glyph('\u{2603}').is_none(), "a snowman is unsupported");

        // The fallback is what those draw as, and it is not blank.
        assert!(glyph_or_fallback('\u{2603}').iter().any(|r| *r != 0));
        assert_eq!(glyph_or_fallback('\u{2603}'), &FALLBACK_GLYPH);
        // ...and a supported character is not replaced by it.
        assert_ne!(glyph_or_fallback('A'), &FALLBACK_GLYPH);
    }

    /// The table is indexed by code point, so the order in the art matters.
    #[test]
    fn glyphs_are_in_code_point_order() {
        assert_eq!(glyph('0').unwrap(), &FONT8X8[0x30 - 0x20]);
        assert_eq!(glyph('A').unwrap(), &FONT8X8[0x41 - 0x20]);
        assert_eq!(glyph('z').unwrap(), &FONT8X8[0x7A - 0x20]);
        // '0' and 'O' differ, so the index is not accidentally off by one.
        assert_ne!(glyph('0').unwrap(), glyph('O').unwrap());
    }
}
