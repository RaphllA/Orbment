# Pinned public assets. Network access is only needed when packaging a cold cache.
function Get-OrbmentOcrAssets([string]$BuildDir) {
    $cache = Join-Path $BuildDir 'ocr-assets'
    New-Item -ItemType Directory -Force -Path $cache | Out-Null
    function Get-VerifiedAsset([string]$Url, [string]$Sha256) {
        $file = Join-Path $cache ($Url.Split('/')[-1])
        if ((Test-Path -LiteralPath $file) -and (Get-FileHash -LiteralPath $file).Hash -eq $Sha256) {
            return $file
        }
        $partial = "$file.download"
        Invoke-WebRequest -Uri $Url -OutFile $partial -TimeoutSec 180
        if ((Get-FileHash -LiteralPath $partial).Hash -ne $Sha256) {
            throw "OCR asset checksum mismatch: $Url"
        }
        [IO.File]::Move($partial, $file, $true)
        return $file
    }

    $origin = 'https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv6'
    $det = Get-VerifiedAsset "$origin/det/PP-OCRv6_det_small.onnx" '090f04abcd9d9a7498bc4ebf677e4cb9bdce1fe4197ddb7e529f1ef44e1ff94f'
    $rec = Get-VerifiedAsset "$origin/rec/PP-OCRv6_rec_small.onnx" '6f327246b50388f3c176ae304bd95767ea6dc0c9ae92153ef8cbe210b3c14884'
    # The final metadata field in this exact recognizer is its UTF-8 dictionary.
    $dict = Join-Path $cache 'ppocr_v6_keys.txt'
    $keys = [byte[]]::new(74946)
    $model = [IO.File]::OpenRead($rec)
    try {
        $null = $model.Seek(-$keys.Length, [IO.SeekOrigin]::End)
        if ($model.Read($keys, 0, $keys.Length) -ne $keys.Length) { throw 'Incomplete OCR dictionary' }
    } finally { $model.Dispose() }
    [IO.File]::WriteAllBytes($dict, $keys)
    if ((Get-FileHash -LiteralPath $dict).Hash -ne 'f7aa897ca828a4c7c9e2739c30f9161a33306d532f020bcdb91dcfb664a5507e') {
        throw 'PP-OCRv6 dictionary checksum mismatch'
    }

    $ort = Get-VerifiedAsset 'https://github.com/microsoft/onnxruntime/releases/download/v1.32.0/onnxruntime-win-x64-1.32.0.zip' 'aaa1d04fcf86bd31e84b90bc0cbde80e632bd0720dcc5d8ba05c4fe45c09d127'
    $archive = [IO.Compression.ZipFile]::OpenRead($ort)
    try {
        foreach ($entry in 'lib/onnxruntime.dll','LICENSE','ThirdPartyNotices.txt') {
            $item = $archive.GetEntry("onnxruntime-win-x64-1.32.0/$entry")
            [IO.Compression.ZipFileExtensions]::ExtractToFile($item, (Join-Path $cache $item.Name), $true)
        }
    } finally { $archive.Dispose() }

    return [ordered]@{
        'OrbmentData/models/PP-OCRv6_det_small.onnx' = $det
        'OrbmentData/models/PP-OCRv6_rec_small.onnx' = $rec
        'OrbmentData/models/ppocr_v6_keys.txt' = $dict
        'OrbmentData/models/onnxruntime.dll' = (Join-Path $cache 'onnxruntime.dll')
        'licenses/ONNX-Runtime-LICENSE.txt' = (Join-Path $cache 'LICENSE')
        'licenses/ONNX-Runtime-ThirdPartyNotices.txt' = (Join-Path $cache 'ThirdPartyNotices.txt')
    }
}
