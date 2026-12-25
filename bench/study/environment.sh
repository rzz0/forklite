#!/usr/bin/env bash
# Records the machine and toolchain the experiments ran on.
#   bash bench/study/environment.sh > bench/out/environment.txt
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:/c/Program Files/Go/bin:$PATH"
echo "recorded: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "--- operating system"
if command -v powershell.exe >/dev/null 2>&1; then
  powershell.exe -NoProfile -Command "
    \$os = Get-CimInstance Win32_OperatingSystem
    \$cpu = Get-CimInstance Win32_Processor
    \$cs = Get-CimInstance Win32_ComputerSystem
    'os: ' + \$os.Caption
    'cpu: ' + \$cpu.Name.Trim() + ', ' + \$cpu.NumberOfCores + ' cores, ' + \$cpu.NumberOfLogicalProcessors + ' threads, max ' + \$cpu.MaxClockSpeed + ' MHz'
    'memory: ' + [math]::Round(\$cs.TotalPhysicalMemory / 1GB, 1) + ' GiB'
    'power plan: ' + ((powercfg /getactivescheme) -replace '.*\((.*)\).*', '\$1')
    'virtualisation: ' + \$cs.HypervisorPresent
  " | tr -d '\r'
else
  # Under Git Bash the name of the system has the exact build of Windows in it.
  if [ "$(uname -s)" = Linux ]; then uname -srm; fi
  grep -m1 'model name' /proc/cpuinfo 2>/dev/null
  nproc 2>/dev/null
  grep MemTotal /proc/meminfo 2>/dev/null
fi
echo "--- toolchain"
rustc --version --verbose | tr -d '\r'
cargo --version
go version 2>/dev/null
python --version 2>&1
echo "--- dependencies"
grep -A1 -E '^name = "(rusqlite|libsqlite3-sys|parking_lot)"' Cargo.lock | grep -v '^--'
grep -E 'go-sqlite3|^go ' bench/peers/ncruces/go.mod
echo "--- source"
echo "commit: $(git rev-parse HEAD)"
echo "files changed since that commit:"
git status --short
