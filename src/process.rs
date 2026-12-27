//! Process helpers shared by GUI and backend features.

use std::process::Command;

/// Build a command for a background helper process (PowerShell speech/audio,
/// AWS CLI, MCP stdio servers). On Windows the GUI binary uses the `windows`
/// subsystem and has no attached console; spawning a console-subsystem child
/// without `CREATE_NO_WINDOW` makes Windows allocate a visible console window
/// that flashes and disappears when the helper exits.
pub fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}
