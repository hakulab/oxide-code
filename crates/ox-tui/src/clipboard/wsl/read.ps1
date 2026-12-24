$ErrorActionPreference = 'Stop'
$text = Get-Clipboard -Raw
if ($null -ne $text -and $text.Length -gt 0) {
    $bytes = [System.Text.UTF8Encoding]::new($false).GetBytes($text)
    $stdout = [Console]::OpenStandardOutput()
    $stdout.Write($bytes, 0, $bytes.Length)
    $stdout.Flush()
}
