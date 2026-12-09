$ErrorActionPreference = "Stop"
$path = "C:\Users\JoeCHK\activity-daemon\pa-timesheet-flow\timesheet-digest-flow.json"
$text = Get-Content $path -Raw -Encoding UTF8
$d = $text | ConvertFrom-Json
Write-Host "JSON valid"

# Flat extraction (no recursion needed - all names are unique across the file):
# 1) every action/loop/trigger name = a key immediately followed by "type":
$names = [regex]::Matches($text, '"([A-Za-z_][A-Za-z0-9_]*)":\s*\{\s*"type":') | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
Write-Host ("declared typed nodes (" + $names.Count + "): " + ($names -join ", "))

# 2) all referenced names from expressions
$bodyRefs = [regex]::Matches($text, "body\('([^']+)'\)") | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
$outRefs  = [regex]::Matches($text, "outputs\('([^']+)'\)") | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
$itemRefs = [regex]::Matches($text, "items\('([^']+)'\)") | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
$varRefs  = [regex]::Matches($text, "variables\('([^']+)'\)") | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique

# variables initialized (inside InitializeVariable blocks)
$initVars = [regex]::Matches($text, '\{\s*"name":\s*"([^"]+)",\s*"type":\s*"(\w+)",\s*"value"') | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
Write-Host ("init vars: " + ($initVars -join ", "))

$allNodes = $names + $initVars
$badBody = $bodyRefs | Where-Object { -not ($allNodes -contains $_) }
$badOut  = $outRefs  | Where-Object { -not ($allNodes -contains $_) }
$badVar  = $varRefs  | Where-Object { -not ($initVars -contains $_) }

# loop refs: must be declared as typed nodes
$badItem = $itemRefs | Where-Object { -not ($names -contains $_) }

Write-Host ("bad body() refs: " + ($(if ($badBody) { $badBody -join ", " } else { "none" })))
Write-Host ("bad outputs() refs: " + ($(if ($badOut) { $badOut -join ", " } else { "none" })))
Write-Host ("bad variables() refs: " + ($(if ($badVar) { $badVar -join ", " } else { "none" })))
Write-Host ("bad items() loop refs: " + ($(if ($badItem) { $badItem -join ", " } else { "none" })))

# 3) runAfter targets must exist among declared nodes
$badRA = @()
foreach ($m in [regex]::Matches($text, '"runAfter":\s*\{\s*"([^"]+)":')) {
  $t = $m.Groups[1].Value
  if (-not ($names -contains $t)) { $badRA += $t }
}
$badRA = $badRA | Sort-Object -Unique
Write-Host ("bad runAfter targets: " + ($(if ($badRA) { $badRA -join ", " } else { "none" })))

# 4) variable write targets (SetVariable/AppendToArrayVariable) must be initialized
$writeTargets = [regex]::Matches($text, '"(?:SetVariable|AppendToArrayVariable)"[\s\S]{0,80}?"name":\s*"([^"]+)"') | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
$badWrite = $writeTargets | Where-Object { -not ($initVars -contains $_) }
Write-Host ("bad var write targets: " + ($(if ($badWrite) { $badWrite -join ", " } else { "none" })))

# 5) scoping: items('X') may only appear inside X's own block - approximate check:
#    verify each items() usage position comes after the loop's start position and before its end
foreach ($m in [regex]::Matches($text, "items\('([^']+)'\)")) {
  $loop = $m.Groups[1].Value
  $loopDecl = [regex]::Match($text, ('"' + $loop + '":\s*\{')).Index
  if ($m.Index -lt $loopDecl) { Write-Host ("SCOPE VIOLATION: items('" + $loop + "') used before declaration") }
}
Write-Host "scoping position check done"
