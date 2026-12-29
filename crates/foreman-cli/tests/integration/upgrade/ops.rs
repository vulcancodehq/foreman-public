use super::*;

#[test]
fn elevated_service_commands_run_the_system_sudo() {
    let cmd = elevated_service_command(
        "launchctl",
        &[OsStr::new("print"), OsStr::new("system/example")],
        false,
    );
    assert_eq!(cmd.get_program(), "/usr/bin/sudo");
    assert!(
        cmd.get_args()
            .eq(["--", "launchctl", "print", "system/example"])
    );
}
