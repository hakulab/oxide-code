$ErrorActionPreference = 'Stop'
$reader = [System.IO.StreamReader]::new(
    [Console]::OpenStandardInput(),
    [System.Text.UTF8Encoding]::new($false),
    $false
)
try {
    $text = $reader.ReadToEnd()
} finally {
    $reader.Dispose()
}
if ($text.Length -eq 0) {
    Set-Clipboard -Value $null
} else {
    Set-Clipboard -Value $text
}
