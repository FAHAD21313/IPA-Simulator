// AUDIT HARNESS (development-only, injected into a throwaway worktree as a
// child module of `arm64` under #[cfg(test)]). Never part of production code.
//
// Reads hex words (one per line) from $AUDIT_WORDS and writes, per word:
//   <word> <OK|ERR> <isa_tables mnemonic or '-'> <Decoded variant or '-'>
// to $AUDIT_OUT_DIR/decode.tsv.

#[test]
fn audit_probe_decode() {
    let Some(words) = std::env::var_os("AUDIT_WORDS") else {
        return;
    };
    let out_dir = std::env::var_os("AUDIT_OUT_DIR").expect("AUDIT_OUT_DIR");
    let text = std::fs::read_to_string(words).expect("read words");
    let mut out = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let w = u32::from_str_radix(line, 16).expect("hex word");
        let r = super::decode(w);
        let mnemonic = crate::isa::decode_instruction(w).unwrap_or("-");
        let variant = match &r {
            Ok(d) => format!("{d:?}")
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("")
                .to_string(),
            Err(_) => "-".to_string(),
        };
        out.push_str(&format!(
            "{w:08x}\t{}\t{mnemonic}\t{variant}\n",
            if r.is_ok() { "OK" } else { "ERR" }
        ));
    }
    let name = std::env::var("AUDIT_DECODE_NAME").unwrap_or_else(|_| "decode.tsv".into());
    std::fs::write(std::path::Path::new(&out_dir).join(name), out).expect("write");
}
