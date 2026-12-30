param([switch]$Desktop)
$ErrorActionPreference='Stop'
Set-Location (Split-Path $PSScriptRoot)
$env:FUGUANG_TOKEN=[guid]::NewGuid().ToString()
$env:FUGUANG_DATA=Join-Path $env:TEMP ("fuguang-smoke-"+$env:FUGUANG_TOKEN)
$env:FUGUANG_BIND='127.0.0.1:19857'
$url="http://$env:FUGUANG_BIND"
$headers=@{Authorization="Bearer $env:FUGUANG_TOKEN"}
$proc=Start-Process -FilePath "$pwd\target\release\fuguang-server.exe" -WindowStyle Hidden -PassThru
try {
    Start-Sleep -Seconds 1
    if($proc.HasExited){throw 'Could not bind smoke test port'}
    $manifest=Invoke-RestMethod "$url/manifest.json"
    if ($manifest.share_target.action -ne '/share') {throw 'Manifest error'}
    $entry=Invoke-RestMethod "$url/notes" -Method Post -Headers $headers -ContentType 'application/json' -Body '{"content":"capture #work"}'
    $patch=Invoke-RestMethod "$url/notes/$($entry.id)" -Method Patch -Headers $headers -ContentType 'application/json' -Body '{"status":"archived","reflection":"hello"}'
    $delta=Invoke-RestMethod "$url/notes?since=$($entry.updated_at)&tag=work&q=hello" -Headers $headers
    if($delta[0].status -ne 'archived'){throw 'Delta error'}
    $upload=curl.exe -fsS -H "Authorization: Bearer $env:FUGUANG_TOKEN" -F 'collect=1' -F 'file=@crates/fuguang-server/src/icon.png' "$url/upload" | ConvertFrom-Json
    $asset=Invoke-WebRequest "$url/assets/$($upload.thumb_path)" -UseBasicParsing -Headers $headers
    if ($asset.Headers['Content-Type'] -ne 'image/webp'){throw 'Image error'}
    Write-Output "REST + WebP + PWA OK. Working set $($proc.WorkingSet64) bytes"
    if ($Desktop) {
        $env:LOCALAPPDATA=Join-Path $env:FUGUANG_DATA 'desktop'
        $client=New-Item -ItemType Directory -Force (Join-Path $env:LOCALAPPDATA 'Fuguang')
        $backup=Join-Path $env:FUGUANG_DATA 'export'
        $cfg=@{url=$url;token=$env:FUGUANG_TOKEN;path=$backup;light=$false} | ConvertTo-Json
        [IO.File]::WriteAllText((Join-Path $client.FullName 'settings.json'),$cfg)
        $watch=[Diagnostics.Stopwatch]::StartNew()
        $ui=Start-Process -FilePath "$pwd\target\release\fuguang-desktop.exe" -PassThru -WindowStyle Hidden -RedirectStandardError "$pwd\desktop.log"
        try {
            do {
                Start-Sleep -Milliseconds 100
                $ui.Refresh()
                if ($ui.HasExited) {Get-Content desktop.log;throw "Desktop exited $($ui.ExitCode)"}
                if (!$startup -and $ui.MainWindowHandle -ne 0) {$startup=$watch.ElapsedMilliseconds}
                $md=Join-Path $backup "$($upload.id).md"
                if (Test-Path $md) {break}
            } while ($watch.ElapsedMilliseconds -lt 12000)
            if (!(Test-Path $md) -or !(Test-Path (Join-Path $backup "assets/$($upload.image_path)"))) {Get-Content desktop.log;throw 'Missing exported desktop image'}
            Write-Output "Desktop + sync + Markdown OK. Window observed at $startup ms. Working set $($ui.WorkingSet64) bytes"
        } finally {
            if (!$ui.HasExited) {Stop-Process -Id $ui.Id}
        }
    }
} finally {
    if (!$proc.HasExited) {Stop-Process -Id $proc.Id}
}