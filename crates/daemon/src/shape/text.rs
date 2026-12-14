use unicode_segmentation::UnicodeSegmentation;

/// Cuts text to a UTF-16 budget on a grapheme boundary.
///
/// The unit is UTF-16 because the budget it mirrors counts JavaScript string
/// length, but the cut lands between user-perceived characters: cutting per
/// `char` keeps an astral character whole while still splitting a flag, a
/// skin-tone modifier or a joined emoji family into pieces that render as
/// garbage. The first grapheme is always kept, even when it alone exceeds the
/// budget, so a cut never returns nothing where something was asked for.
pub(crate) fn slice_utf16(value: &str, units: usize) -> String {
    if units == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in value.graphemes(true) {
        let width: usize = grapheme.chars().map(char::len_utf16).sum();
        if used + width > units && !out.is_empty() {
            break;
        }
        out.push_str(grapheme);
        used += width;
        if used >= units {
            break;
        }
    }
    out
}

/// The same cut counted in characters rather than UTF-16 units, still on a
/// grapheme boundary.
pub(crate) fn slice_chars(value: &str, chars: usize) -> String {
    if chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in value.graphemes(true) {
        let width = grapheme.chars().count();
        if used + width > chars && !out.is_empty() {
            break;
        }
        out.push_str(grapheme);
        used += width;
        if used >= chars {
            break;
        }
    }
    out
}
