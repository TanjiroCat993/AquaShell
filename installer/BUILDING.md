# AquaShell Installer — build and QA

Native WinForms x64 desktop installer using Windows inbox .NET Framework 4.8 (no external packages).
There is no installer-time network access. The executable contains its app/uninstaller/docs payload.
It uses asInvoker, the current user profile, no admin service/driver, fixed %LOCALAPPDATA%\Programs\AquaShell.
The app's existing updater recognizes this exact installed path.

## Build final release
Supply the verified final merged AquaShell executable, matching SHA-256, final version, and
AGENT_STATUS.md from the merged source checkout. The installer will not accept an old executable
without the explicit --installer-probe contract (exit 73), and rechecks the hash afterward.

    .\build.ps1 -Version 0.9.1 -AppExe 'C:\path\to\aqua_shell.exe' -ExpectedAppSha256 '<64 hex>' -AgentDoc 'C:\path\to\docs\AGENT_STATUS.md'

Output dist-<version>\AquaShell-Setup-<version>.exe, SHA256SUMS.txt and extracted payload.
The output directory must not already exist. Production builds omit all QA-only code.
After a successful targeted Defender scan of the final setup executable and uninstaller, run --verify-package on setup to check embedded resources without running AquaShell.
Both install and uninstall are interactive; --update <pid> opens the normal update confirmation wizard.
No publication is performed by this script.

## QA (no live installation)
    .\build.ps1 -Qa

QA embeds a harmless stub exe and dummy documentation. The QA artifact is NOT a distributable AquaShell.
It uses disposable test paths under out-qa plus a fake registry/process host, and creates a real
Windows .lnk only inside that isolated test area. No real ARP key, Run key or user shortcut is altered.
Test results: out-qa\self-test.txt. Native screenshots are produced in a private, non-visible
Windows desktop on a fresh STA thread. There is no SwitchDesktop call or physical mouse input.
Setup/uninstall complete screens are simulated previews. Actual installation, UAC, startup after
reboot and live uninstall need verification on a disposable Windows user/VM or explicit user approval.

## Ownership and cleanup
The setup writes a fixed manifest of exact filenames and their SHA256. Unknown files are not removed,
modified owned files and unknown preexisting installations are fail-closed. It writes the normal
per-user Windows Uninstall registry entry and the Start menu shortcut; optional per-user Run key
uses the same app name as the existing shell. It preserves %LOCALAPPDATA%\AquaShell and the portable
source checkout. Metadata and owned file operations have rollback; no crash/power-loss journal
is implemented for the installer itself. Do not terminate a wizard mid-operation.

Uninstall starts a self-verified temporary copy (the installed EXE cannot remove itself while mapped).
It waits for the original uninstaller process, then prompts for uninstall. The small temporary EXE
may remain in LocalAppData\Temp for Windows temporary-file cleanup. It does not get a task/service.
The installed app must support --installer-probe (73) and --restore-icons (0 only after complete/no
overrides). Removal is halted if either check fails; normal Windows consent may be needed for restoring
legacy HKLM icon overrides. AquaShell's window receives a standard WM_CLOSE and helpers are awaited,
never forcibly terminated. The optional Claude Code cleanup uses the existing own-hook CLI only.

Old portable installations are not swept or deleted. If an unrelated file/shortcut or older legacy
installation occupies the fixed location, it is intentionally not overwritten; remove that older
install by its own documented method or relocate it before retrying.
