use super::codex_pair_enabled;

#[test]
fn enabled_requires_an_unambiguous_boolean_at_the_pair_path() {
    for (text, expected) in [
        (
            "[[skills.config]]\nenabled = false\n[skills.config.paths]\nroot = '/first'\n[[skills.config]]\nenabled = true\n[skills.config.paths]\nroot = '/second'\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            Some(true),
        ),
        (
            "[[skills.config]]\nenabled = false\nenabled = true\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "[skills.config]\nx = false\n[[skills.config]]\nx = true\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "[[skills.config]]\nx = false\n[skills.config]\nx = true\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "skills = []\n[[skills]]\nx = true\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "[plugins]\n\"pair@vulcancode-local\" = { enabled = true }",
            Some(true),
        ),
        (
            "plugins = { \"pair@vulcancode-local\".enabled = false }",
            Some(false),
        ),
        (
            "[plugins]\n\"pair@vulcancode-local\" = { enabled = true }\n\"pair@vulcancode-local\".other = true",
            None,
        ),
        (
            "[plugins]\n\"pair@vulcancode-local\" = { enabled = true }\n[plugins.\"pair@vulcancode-local\"]\nextra = true",
            None,
        ),
        (
            "[[plugins.\"pair@vulcancode-local\"]]\nenabled = true",
            None,
        ),
        (
            "[a.b.c]\nx = false\n[a]\nb.y = true\n[a.b]\nz = true\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "note = \"\\u+041\"\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "timestamp = 2024-01-01 12:00:00\noffset = 2024-01-01 12:00:00+02:00\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            Some(true),
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true # note",
            Some(true),
        ),
        (
            "[plugins]\n'pair@vulcancode-local'.enabled = false",
            Some(false),
        ),
        (
            "plugins.\"pair@vulcancode-local\".enabled = true",
            Some(true),
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true\n[plugins]\nother = false",
            Some(true),
        ),
        (
            "notes = '''\n[plugins.\"pair@vulcancode-local\"]\nenabled = true\n'''\n",
            None,
        ),
        (
            "notes = \"\"\"\nblocked # inside \\\n   a string\n\"\"\"\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            Some(true),
        ),
        (
            "a = [\n1, # number\n'quoted # value',\n{ path = true },\n]\nplugins.\"pair@vulcancode-local\".enabled=true",
            Some(true),
        ),
        (
            "# [plugins.\"pair@vulcancode-local\"]\n# enabled=true\n",
            None,
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = \"true\"",
            None,
        ),
        (
            "plugins = {}\n[plugins.\"pair@vulcancode-local\"]\nenabled = true",
            None,
        ),
        (
            "plugins = true\nplugins.\"pair@vulcancode-local\".enabled=true",
            None,
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true\nenabled = false",
            None,
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true\n[plugins.\"pair@vulcancode-local\"]",
            None,
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true\n[plugins.'pair@vulcancode-local'.enabled]\n",
            None,
        ),
        (
            "plugins.\"pair@vulcancode-local\".enabled = true\n[plugins]\n",
            None,
        ),
        (
            "[plugins.\"pair@vulcancode-local\"]\nenabled = true\nbad = true other",
            None,
        ),
    ] {
        assert_eq!(
            codex_pair_enabled(text, "pair@vulcancode-local"),
            expected,
            "{text}"
        );
    }
}
