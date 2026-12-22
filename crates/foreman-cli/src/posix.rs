pub(crate) fn quote_posix_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&b))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

pub(crate) fn quote_posix_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| quote_posix_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}
