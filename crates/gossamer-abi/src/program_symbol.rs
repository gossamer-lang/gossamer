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

/// The name a call stack shows for the program frame `name`: the function the
/// user wrote. The compiler names what it makes with a `__`-prefixed segment,
/// so a wrapper it made for a function (`App::serve::__ok_wrap`) reports as
/// that function, and a frame of something the user never wrote
/// (`__gos_test_harness::__gos_test_dispatch`) has no name to show.
#[must_use]
pub fn user_frame_name(name: &str) -> Option<&str> {
    let mut user = name;
    while let Some((head, last)) = user.rsplit_once("::")
        && last.starts_with("__")
    {
        user = head;
    }
    if user.split("::").any(|segment| segment.starts_with("__")) {
        return None;
    }
    Some(user)
}

/// What a call stack shows for the program frames `names`, outermost first:
/// each frame as [`user_frame_name`] names it, or `None` for one it leaves
/// out. A frame of nothing the user wrote is left out, and so is a wrapper
/// whose wrapped function is the next frame, which carries the position of
/// the code the user wrote.
#[must_use]
pub fn shown_frames<'a>(names: &[&'a str]) -> Vec<Option<&'a str>> {
    let users: Vec<Option<&'a str>> = names.iter().map(|name| user_frame_name(name)).collect();
    users
        .iter()
        .enumerate()
        .map(|(index, user)| {
            let wraps = user.is_some_and(|shown| shown != names[index]);
            if wraps && users.get(index + 1).copied().flatten() == *user {
                None
            } else {
                *user
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{shown_frames, source_name, user_frame_name};

    #[test]
    fn a_compiler_made_frame_shows_as_the_function_it_wraps_or_not_at_all() {
        assert_eq!(user_frame_name("App::serve::__ok_wrap"), Some("App::serve"));
        assert_eq!(
            user_frame_name("handle::__env_wrap::__ok_wrap"),
            Some("handle")
        );
        assert_eq!(
            user_frame_name("__gos_test_harness::__gos_test_dispatch"),
            None
        );
        assert_eq!(
            user_frame_name("shapes::Circle::area"),
            Some("shapes::Circle::area")
        );
        assert_eq!(user_frame_name("{closure}"), Some("{closure}"));
        assert_eq!(
            shown_frames(&["main", "App::serve::__ok_wrap", "App::serve"]),
            vec![Some("main"), None, Some("App::serve")]
        );
        assert_eq!(
            shown_frames(&["main", "App::serve::__ok_wrap"]),
            vec![Some("main"), Some("App::serve")]
        );
        assert_eq!(
            shown_frames(&["__gos_test_harness::__gos_test_case_0", "the_test"]),
            vec![None, Some("the_test")]
        );
    }

    #[test]
    fn source_name_undoes_the_program_prefix_and_the_entry_symbols() {
        assert_eq!(source_name("gosu_remove"), "remove");
        assert_eq!(source_name("gosu_gosu_x"), "gosu_x");
        assert_eq!(source_name("gos_main"), "main");
        assert_eq!(source_name("gos_main_shim"), "main");
        assert_eq!(source_name("Model::update"), "Model::update");
    }
}
