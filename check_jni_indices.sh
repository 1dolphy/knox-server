#!/usr/bin/env bash
# Checks every `IDX_*` JNI function-table index in crates/knox-ferric/src/jni.rs against a JDK's
# include/jni.h (the order of `struct JNINativeInterface_`).
#   ./check_jni_indices.sh [path/to/jni.h [path/to/jni.rs]]
# Without an argument: $KNOX_JNI_H, then the JDK that `/usr/libexec/java_home` reports.
set -euo pipefail
cd "$(dirname "$0")"
H="${1:-${KNOX_JNI_H:-}}"
if [ -z "$H" ] && [ -x /usr/libexec/java_home ]; then
    H="$(/usr/libexec/java_home 2>/dev/null || true)/include/jni.h"
fi
[ -f "$H" ] || { echo "NOT RUN: no jni.h (pass a path or set KNOX_JNI_H)"; exit 3; }
python3 -I - "$H" "${2:-crates/knox-ferric/src/jni.rs}" <<'EOF'
import re, sys
h = open(sys.argv[1]).read()
a = h.index("struct JNINativeInterface_ {"); b = h.index("};", a)
table = [m.group(1) or m.group(2) for m in re.finditer(r"void \*(reserved\d);|JNICALL \*(\w+)\)", h[a:b])]
rs = open(sys.argv[2]).read()
ours = re.findall(r"pub const IDX_(\w+): usize = (\d+);", rs)
assert ours, "no IDX_ constants found"
bad = []
for name, idx in ours:
    jni = "".join(p.capitalize() for p in name.lower().split("_"))
    jni = jni.replace("Utf", "UTF").replace("Id", "ID")
    if jni not in table:
        bad.append(f"{name}: {jni} not in jni.h")
    elif table.index(jni) != int(idx):
        bad.append(f"{name}: ours {idx}, jni.h {table.index(jni)}")
# Control: the same comparison on a deliberately shifted index must fail.
name, idx = ours[0]
jni = "".join(p.capitalize() for p in name.lower().split("_"))
assert table.index(jni) != int(idx) + 1, "control: a shifted index must not match"
if bad:
    print("JNI INDEX MISMATCH:\n  " + "\n  ".join(bad)); sys.exit(1)
print(f"jni indices: {len(ours)} checked against {sys.argv[1]} ({len(table)} entries)")
EOF
