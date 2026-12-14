/// `Number.toFixed(digits)` for non-negative values — the one rounding rule
/// every rendered number uses (`ui.ts`'s `toFixed` call sites).
pub(crate) fn to_fixed(value: f64, digits: i32) -> String {
    let scale = 10f64.powi(digits);
    format!("{:.*}", digits as usize, (value * scale).round() / scale)
}

/// `ui.bytes` (cli/ui.ts L76): binary units, one decimal above bytes.
pub(crate) fn format_bytes(value: u64) -> String {
    if value == 0 {
        return "0 B".to_owned();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let size = value as f64;
    let exponent = ((size.ln() / 1024f64.ln()).floor() as usize).min(units.len() - 1);
    let scaled = size / 1024f64.powi(exponent as i32);
    let digits = if exponent == 0 { 0 } else { 1 };
    format!("{} {}", to_fixed(scaled, digits), units[exponent])
}
