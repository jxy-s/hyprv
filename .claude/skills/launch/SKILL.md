# Launch hyprv

Start `hyprv.exe` yourself after a build, so the user gets something ready to test. Pairs with the [build](../build/SKILL.md) and [verify](../verify/SKILL.md) skills.

## For your own checks

Use a data folder of its own. The real one reconnects the user's saved tabs.

```powershell
cargo build
$data = "$env:TEMP\hyprv-check"
$app = Start-Process target\debug\hyprv.exe -ArgumentList '--data-dir', $data -PassThru
Start-Sleep 2
$app.HasExited                                  # False when it is up
Get-Content "$data\hyprv.log" -Tail 50
```

Stop it with `Stop-Process -Id $app.Id`. Its session hosts end with it.

## For the user to test

Leave out `--data-dir`, so they get their own settings and tabs. If hyprv is already running, ask before closing it: it may be the installed one with live sessions.

If it exits at once, look at the end of `hyprv.log` in the data folder (`%LOCALAPPDATA%\hyprv` without `--data-dir`).

## What to report

"Built and started hyprv (pid 12345). Please repeat the steps from <bug>; I'll read the log afterwards." If the build failed or the process died, give the error and the end of the log.

Use `Start-Process`, not a background shell command, which would tie the app's lifetime to the shell.
