# README, "Run a development instance": the daemon and the application on the dev channel, both
# in the foreground. This script starts them and ends them with their children; the job saves
# screenshots of the desktop while it runs.
Set-Location console
$daemon = Start-Process -FilePath cargo -ArgumentList 'run', '-p', 'consoled', '--', '--foreground', '--channel', 'dev' -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 60
$app = Start-Process -FilePath cargo -ArgumentList 'run', '-p', 'console', '--', '--channel', 'dev' -PassThru
Start-Sleep -Seconds 90
Write-Output 'processes:'
Get-Process -Name consoled, console -ErrorAction SilentlyContinue | Format-Table -Property Id, ProcessName, MainWindowTitle, Responding -AutoSize | Out-String | Write-Output
foreach ($process in @($app, $daemon)) { & "$env:SystemRoot\System32\taskkill.exe" /T /F /PID $process.Id | Out-Null }
