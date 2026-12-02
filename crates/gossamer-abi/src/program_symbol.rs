//! How a native build names the program's own functions.

/// The prefix of a program function's symbol whose source name a C symbol
/// could share (`remove`, `getenv`); no C library or runtime symbol starts
/// with it.
pub const PREFIX: &str = "gosu_";

/// The symbol of the program's `main`, which the runtime's C `main` calls.
pub const MAIN: &str = "gos_main";

/// The source name of the program function `symbol` names: `main` for the
/// entry and its shim, the name without [`PREFIX`] for a prefixed one, and
/// `symbol` itself otherwise.
#[must_use]
pub fn source_name(symbol: &str) -> &str {
    if symbol == MAIN || symbol == "gos_main_shim" {
        return "main";
    }
    symbol.strip_prefix(PREFIX).unwrap_or(symbol)
}

#[cfg(test)]
mod tests {
    use super::source_name;

    #[test]
    fn source_name_undoes_the_program_prefix_and_the_entry_symbols() {
        assert_eq!(source_name("gosu_remove"), "remove");
        assert_eq!(source_name("gosu_gosu_x"), "gosu_x");
        assert_eq!(source_name("gos_main"), "main");
        assert_eq!(source_name("gos_main_shim"), "main");
        assert_eq!(source_name("Model::update"), "Model::update");
    }
}
