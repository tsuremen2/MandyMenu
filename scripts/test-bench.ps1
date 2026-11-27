# CPU-only flip runner checks. Extract helpers without executing flip.ps1 or a title.
$ErrorActionPreference = 'Stop'
$tokens = $null
$parseErrors = $null
$cases = @(
    @{ value = ''; expected = '""' },
    @{ value = 'D:\Game Folder\title.exe'; expected = '"D:\Game Folder\title.exe"' },
    @{ value = 'D:\trailing\'; expected = '"D:\trailing\\"' },
    @{ value = 'a"b'; expected = '"a\"b"' },
    @{ value = 'a\"b'; expected = '"a\\\"b"' },
    @{ value = '$(literal) & spaces'; expected = '"$(literal) & spaces"' }
)
$flipAst = [Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'flip.ps1'), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
$flipQuote = $flipAst.Find({ param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Quote-Argument'
}, $true)
if ($null -eq $flipQuote) { throw 'Missing flip Quote-Argument helper' }
. ([scriptblock]::Create($flipQuote.Extent.Text))
foreach ($case in $cases) {
    if ((Quote-Argument $case.value) -cne $case.expected) { throw 'Flip argument quoting differs' }
}
Write-Host 'flip.ps1: syntax and 6 argument-quoting cases passed; no process launched'
