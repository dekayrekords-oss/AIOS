//! Borrowed, allocation-free rows with the assistant's existing word-wrap policy.

/// Visit exactly the rows produced by the owned wrap_text API, including empty
/// newline rows and retained spaces. Width counts Unicode scalar values, not bytes.
pub fn visit_wrapped_lines<'a>(text: &'a str, width: usize, mut emit: impl FnMut(&'a str)) {
    if width == 0 {
        return;
    }
    let mut row = Row { start: 0, end: 0, count: 0 };
    let mut word_start = 0;
    let mut emitted = false;
    let mut output = |line| {
        emitted = true;
        emit(line);
    };
    for (at, ch) in text.char_indices() {
        if ch != ' ' && ch != '\n' {
            continue;
        }
        flush_word(text, word_start, at, width, &mut row, &mut output);
        let after = at + ch.len_utf8();
        if ch == '\n' || row.count == width {
            output(&text[row.start..row.end]);
            row = Row { start: after, end: after, count: 0 };
        } else {
            if row.count == 0 {
                row.start = at;
            }
            row.end = after;
            row.count += 1;
        }
        word_start = after;
    }
    flush_word(text, word_start, text.len(), width, &mut row, &mut output);
    // End the callback's borrow of emitted before inspecting it.
    drop(output);
    if row.count > 0 || !emitted {
        emit(&text[row.start..row.end]);
    }
}

struct Row {
    start: usize,
    end: usize,
    count: usize,
}

fn flush_word<'a>(
    text: &'a str, mut start: usize, end: usize, width: usize,
    row: &mut Row, emit: &mut impl FnMut(&'a str),
) {
    let mut chars = text[start..end].chars().count();
    if chars == 0 {
        return;
    }
    if row.count > 0 && row.count.saturating_add(chars) > width {
        emit(&text[row.start..row.end]);
        row.count = 0;
    }
    while chars > width {
        let split = start + text[start..end].char_indices().nth(width)
            .map(|(at, _)| at).unwrap_or(end - start);
        emit(&text[start..split]);
        start = split;
        chars -= width;
    }
    if row.count == 0 {
        row.start = start;
    }
    row.end = end;
    row.count += chars;
}
