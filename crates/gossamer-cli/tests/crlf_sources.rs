//! A source saved with CRLF line endings, as a Windows checkout writes it,
//! runs as its LF form does on every tier.

mod common;

use common::Tier;

const SOURCE: &str = r#"fn main() {
    let s = """
    a = 1
    b = 2
    """
    let t = f"""
    x {s.len()}
    """
    println(f"{s:?} {t:?}")
}
"#;

#[test]
fn triple_quoted_strings_read_crlf_line_breaks_as_line_breaks() {
    let crlf = SOURCE.replace('\n', "\r\n");
    for tier in [Tier::Bytecode, Tier::Vm, Tier::Llvm] {
        let out = common::gos_run_on(tier, &crlf, None, &[]);
        assert!(out.status.success(), "{tier:?}: {}", common::stderr(&out));
        assert_eq!(
            common::stdout(&out).trim_end(),
            r#""a = 1\nb = 2" "x 11""#,
            "{tier:?}"
        );
    }
}
