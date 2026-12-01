# Stuur regels naar de controller en toon wat er terugkomt.
#   powershell -File tools/serial.ps1 -Port COM15 -Lines "VERSION;READ" -Seconds 3
# Met -Bootsel1200 wordt alleen een "1200-baud touch" gedaan (Pico SDK-firmware
# herstart dan in de USB-bootloader).
param(
    [Parameter(Mandatory = $true)][string]$Port,
    [string[]]$Lines = @(),
    [double]$Seconds = 3,
    [switch]$Bootsel1200
)

if ($Bootsel1200) {
    $sp = New-Object System.IO.Ports.SerialPort $Port, 1200
    $sp.DtrEnable = $true
    $sp.Open()
    Start-Sleep -Milliseconds 100
    $sp.DtrEnable = $false
    $sp.Close()
    Write-Output "1200-baud touch verstuurd naar $Port"
    exit 0
}

$sp = New-Object System.IO.Ports.SerialPort $Port, 115200
$sp.DtrEnable = $true   # zoals Web Serial; de firmware stuurt alleen met DTR hoog
$sp.RtsEnable = $true
$sp.NewLine = "`n"
$sp.ReadTimeout = 200
$sp.Open()
try {
    Start-Sleep -Milliseconds 300
    $sp.DiscardInBuffer()
    # Via "powershell -File" komt een lijst als één string binnen: splits op ';'
    foreach ($l in ($Lines | ForEach-Object { $_ -split ';' } | Where-Object { $_ -ne '' })) {
        $sp.Write("$l`n")
        Write-Output "TX  $l"
        Start-Sleep -Milliseconds 150
    }
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $rx = $sp.ReadLine().TrimEnd("`r")
            if ($rx.Length -gt 0) { Write-Output "RX  $rx" }
        } catch [System.TimeoutException] { }
    }
} finally {
    $sp.Close()
}
