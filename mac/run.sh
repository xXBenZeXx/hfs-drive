#!/bin/bash
# Lets macOS judge what HFS Drive writes: with Apple's own checker, by comparing every file, and by working
# on the same volume. Then HFS Drive goes on where the Mac has stopped, and the Mac judges again.
# Made for the virtual Macs of GitHub, see .github/workflows/mac.yml. It only uses images in a folder of its
# own, but these are tests: do not run it on a Mac with anything important on it.
#
# PARTS: some of "rounds", "encrypted", "halfway", "interrupted", "control", "hfs" and "random", or nothing for all
# MINUTES: goes on with random work until so many minutes are over   SEED: a number for everything random
cd "$(dirname "$0")/.." || exit 1
export LC_ALL=en_US.UTF-8
W="${RUNNER_TEMP:-/tmp}/hfs-drive"
rm -rf "${W:?}"
mkdir -p "$W/lists" "$W/samples" "$W/report" "$W/tmp" || exit 1
T="$W/tmp"; LOG="$W/report/log.txt"; : > "$LOG"
BAD=0; GOOD=0; SAVED=0; DEV=""; VOLS=""; MP=""; KIND=apfs; EACH=1; SECRET=0; BLIND=0
NO_VERDICT="failed to enable crypto I/O mode"
PASSWORD=geheim  # of all encrypted volumes, see PASSWORD in core/tests/support/blank.rs
VERSION=2811160007000004; export SEED="${SEED:-1}"

say() { echo "$(date +%H:%M:%S) $*"; echo "### $(date +%H:%M:%S) $*" >> "$LOG"; }
problem() { say "   PROBLEM: $*"; BAD=$((BAD + 1)); }
# GitHub shows this even if the Mac does not answer any more.
progress() {
  [ -n "${GH_TOKEN:-}" ] || return 0
  gh api --silent "repos/$GITHUB_REPOSITORY/statuses/$GITHUB_SHA" -f state="${2:-pending}" -f context="$NAME" -f description="$(date +%H:%M:%S) $1" >> "$LOG" 2>&1
}
# One value of what the Mac knows about a disk: it is in the line behind its name.
info() { diskutil info -plist "$1" 2>/dev/null | awk -v k="<key>$2</key>" 'f { gsub(/^[ \t]+|[ \t]+$/, ""); gsub(/^<[a-z]+>|<\/[a-z]+>$/, ""); print; exit } index($0, k) { f = 1 }'; }

# Attaches an image without mounting it. DEV is the disk, VOLS are its volumes.
attach() {
  local try d
  DEV=""; VOLS=""; KIND=apfs
  hdiutil attach -nomount -noverify "$1" > "$T/attach.txt" 2>> "$LOG" ||
    hdiutil attach -nomount -noverify -imagekey diskimage-class=CRawDiskImage "$1" > "$T/attach.txt" 2>> "$LOG" || return 1
  cat "$T/attach.txt" >> "$LOG"
  DEV=$(awk '/^\/dev\/disk/ { print $1; exit }' "$T/attach.txt")
  [ -n "$DEV" ] || return 1
  for try in 1 2 3 4 5 6 7 8 9 10; do
    for d in $(awk '/^\/dev\/disk[0-9]+/ { print $1 }' "$T/attach.txt"); do
      case "$(info "$d" FilesystemType)" in
        apfs) VOLS="$VOLS $d" ;;
        hfs) VOLS="$VOLS $d"; KIND=hfs; DEV=$d ;;
      esac
    done
    [ -n "$VOLS" ] && return 0
    sleep 0.5
    # The volumes can appear a moment later.
    volumes_now > "$T/attach.txt"
  done
  return 0
}
volumes_now() {  # all APFS volumes on DEV
  diskutil list 2>/dev/null | awk -v store="$(basename "$DEV")" '
    /^\/dev\/disk/ { disk = $1; sub(/:$/, "", disk) }
    /Physical Store/ { mine = index($0, store) > 0 }
    /APFS Volume/ && mine { print "/dev/" $NF }'
}
detach() {
  local try
  [ -n "$DEV" ] || return 0
  for try in 1 2 3 4 5 6; do hdiutil detach "$DEV" >> "$LOG" 2>&1 && return 0; sleep 1; done
  hdiutil detach -force "$DEV" >> "$LOG" 2>&1
}
is_secret() { case "$(info "$1" Encryption)$(info "$1" FileVault)" in *true*) ;; *) return 1 ;; esac; }
unlocked() {  # opens an encrypted volume without mounting it
  is_secret "$1" && [ "$(info "$1" Locked)" != "<false/>" ] || return 0
  diskutil apfs unlockVolume "$1" -nomount -passphrase "$PASSWORD" > "$T/unlock.txt" 2>&1 && { cat "$T/unlock.txt" >> "$LOG"; return 0; }
  cat "$T/unlock.txt" >> "$LOG"
  grep -qi "not locked\|already" "$T/unlock.txt" && return 0
  problem "$(info "$1" VolumeName) does not open with its password"
  return 1
}
mounted() {  # mounts a volume and sets MP
  MP=""
  unlocked "$1" || return 1
  diskutil mount nobrowse "$1" >> "$LOG" 2>&1 || diskutil mount "$1" >> "$LOG" 2>&1 || return 1
  MP=$(info "$1" MountPoint)
  case "$MP" in /Volumes/?*) [ -d "$MP" ] ;; *) MP=""; return 1 ;; esac
}
unmounted() {
  local try
  for try in 1 2 3 4 5 6; do diskutil unmount "$1" >> "$LOG" 2>&1 && return 0; sleep 1; done
  diskutil unmount force "$1" >> "$LOG" 2>&1
}
kernel() { log show --last 1m --style compact --predicate 'sender == "apfs" OR sender == "HFS"' 2>/dev/null | tail -30 >> "$LOG"; }
files_of() { find . -type f ! -path './.fseventsd/*' ! -path './.Spotlight-V100/*' ! -path './.Trashes/*' ! -name .DS_Store "$@"; }
sums_of() { files_of -print0 | sort -z | xargs -0 shasum -a 256 2>> "$LOG"; }

# Apple's checker. It changes nothing.
judge() {
  local r v
  echo "--- checker: $1 $2" >> "$LOG"
  # shellcheck disable=SC2086
  for v in $VOLS; do unlocked "$v"; done
  if [ $KIND = hfs ]; then sudo fsck_hfs -n -f "$DEV"; else sudo fsck_apfs -n "$DEV"; fi > "$T/fsck.txt" 2>&1
  r=$?
  cat "$T/fsck.txt" >> "$LOG"; echo "--- result $r" >> "$LOG"
  # It says the same about encrypted volumes that only this Mac has ever written, see secret_control.
  [ "$BLIND" = 1 ] && grep -q "$NO_VERDICT" "$T/fsck.txt" && return 0
  if [ $r != 0 ] || grep -qi "error:\|warning:\|corrupt\|is invalid\|could not be verified" "$T/fsck.txt"; then
    problem "$1: Apple's checker found something $2 (result $r)"
    grep -i "error\|warning\|invalid\|corrupt" "$T/fsck.txt" | head -4
    return 1
  fi
}
# macOS decrypts everything on a copy of the image. It has to find and to open every part of it for that, and
# then its checker can look at all of it.
judge_open() {  # judge_open IMAGE NAME WHEN
  local copy="$T/open.${1##*.}" v some="" was=$BAD
  # If the checker can look into encrypted volumes itself, some of them are enough.
  [ $SECRET = 1 ] && { [ $BLIND = 1 ] || [ $((GOOD % 4)) = 0 ]; } || return 0
  rm -f "$copy"; cp -c "$1" "$copy"
  attach "$copy" || { problem "$2: the Mac does not open a copy"; return; }
  for v in $VOLS; do
    is_secret "$v" || continue
    mounted "$v" || { problem "$2: $(info "$v" VolumeName) cannot be mounted $3"; kernel; continue; }
    diskutil apfs decryptVolume "$v" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "$2: macOS does not decrypt $(info "$v" VolumeName) $3"
    settled "$v"; unmounted "$v"
    if is_secret "$v"; then problem "$2: $(info "$v" VolumeName) is still encrypted"; else some=1; fi
  done
  [ -z "$some" ] || judge "$2 without encryption" "$3"
  detach; rm -f "$copy"
  [ $BAD = "$was" ] || save "$1" .open
}
# Keeps a copy of an image with a problem.
save() {
  [ $SAVED -lt 6 ] && [ "$(stat -f %z "$1")" -lt 700000000 ] || return 0
  SAVED=$((SAVED + 1)); gzip -1 -c "$1" > "$W/report/$(basename "$1")$2.gz"
}

# macOS works with the volume in the current folder, which is always below /Volumes.
change() {
  local i f n=$((SEED % 9)) to="Mac was here"
  case "$PWD" in /Volumes/?*) ;; *) return 1 ;; esac
  mkdir "$to" 2>> "$LOG" || return 1
  for i in $(seq 1 150); do echo "Mac $i" > "$to/$i.txt" || return 1; done
  dd if=/dev/urandom of="$to/random.bin" bs=65536 count=20 2>/dev/null
  ln "$to/1.txt" "$to/hard link.txt"; ln -s 1.txt "$to/link"
  for i in $(seq 100 140); do rm "./${to:?}/${i:?}.txt"; done
  {
    cp -c "$to/random.bin" "$to/clone.bin" && echo changed >> "$to/clone.bin"
    echo start > "$to/holes"; echo end | dd of="$to/holes" bs=1 seek=3000000 conv=notrunc
    seq 1 30000 > "$to/numbers"; ditto --hfsCompression "$to/numbers" "$to/compressed"
    xattr -w com.example.small 1234 "$to/2.txt"
    xattr -w com.example.large "$(head -c 3000 "$to/random.bin" | xxd -p | tr -d '\n')" "$to/3.txt"
    chflags hidden "$to/4.txt"; chflags uchg "$to/5.txt"
    mkdir -p "$to/a/b/c" && echo x > "$to/a/b/c/x" && mv "$to/a/b" "$to/b"
  } 2>/dev/null
  files_of ! -path './Mac was here/*' | sort > "$T/list.txt"
  while IFS= read -r f; do
    n=$((n + 1))
    case $((n % 9)) in
      1) rm -f "./${f:?}" ;;
      2) mv "$f" "$to/moved $n" ;;
      3) echo "more from the Mac" >> "$f" ;;
      4) cp -c "$f" "$to/copy $n"; echo x >> "$f" ;;
      5) : > "$f" ;;
      6) ln "$f" "$to/linked $n" ;;
    esac
    [ $n -ge 900 ] && break
  done < "$T/list.txt" 2>> "$LOG"
  return 0
}

# Checks one image, lets macOS change it, and moves it to another folder.
one() {
  local name f v label list all good line before=$BAD image
  name=$(basename "${1%.*}"); image="$2/$name.after.${1##*.}"
  mv "$1" "$image" || return
  [ $EACH = 1 ] && progress "$name"
  judge_open "$image" "$name" "in what HFS Drive has written"
  attach "$image" || { problem "$name: the Mac does not open the image"; return; }
  [ -n "$VOLS" ] || { problem "$name: the Mac sees no volume in it"; kernel; }
  judge "$name" "in what HFS Drive has written" || save "$image" .written
  for v in $VOLS; do
    label=$(info "$v" VolumeName); list=$(grep -lx -- "$label" "$(dirname "$1")/$name".*.txt 2>/dev/null | head -1)
    mounted "$v" || { problem "$name: $label cannot be mounted"; kernel; continue; }
    if [ -z "$list" ] || ! cd "$MP"; then problem "$name: there is no list for $label"; unmounted "$v"; continue; fi
    : > "$T/sums.txt"; : > "$T/missing.txt"
    while IFS= read -r line; do
      f=${line#*  }
      if [ -f "$f" ]; then printf '%s\n' "$line" >> "$T/sums.txt"; elif [ ! -e "$f" ] && [ ! -L "$f" ]; then echo "$f" >> "$T/missing.txt"; fi
    done < <(tail -n +2 "$list")
    if [ -s "$T/missing.txt" ]; then
      problem "$name: $(wc -l < "$T/missing.txt" | tr -d ' ') files in $label cannot be found"; cp "$T/missing.txt" "$W/report/$name.$label.missing.txt"
    fi
    all=$(wc -l < "$T/sums.txt" | tr -d ' ')
    if [ "$all" -gt 0 ]; then
      shasum -a 256 -c "$T/sums.txt" > "$T/compare.txt" 2>> "$LOG"
      good=$(LC_ALL=C grep -c ': OK$' "$T/compare.txt")
      if [ "$good" != "$all" ]; then
        problem "$name: $((all - good)) of $all files in $label are wrong"; LC_ALL=C grep -v ': OK$' "$T/compare.txt" > "$W/report/$name.$label.wrong.txt"
      fi
    fi
    find . -ls > "$T/ls.txt" 2> "$T/find.txt"
    if [ -s "$T/find.txt" ]; then
      problem "$name: $(wc -l < "$T/find.txt" | tr -d ' ') names in $label are listed, but cannot be opened"; cp "$T/find.txt" "$W/report/$name.$label.lost.txt"
    fi
    change || problem "$name: the Mac could not write on $label"
    echo "$name: $(df -k . | tail -1 | awk '{ print int($4 / 4) }') blocks free after the work of macOS" >> "$LOG"
    sums_of > "$2/$name.$label.after.txt"
    cd "$ROOT" || exit 1
    unmounted "$v"
  done
  judge "$name" "after macOS has worked with it"
  detach
  judge_open "$image" "$name" "after macOS has worked with it"
  case "$name" in secret-*) gzip -1 -c "$image" > "$W/report/after-$name.dmg.gz" ;; esac
  if [ $BAD = "$before" ]; then
    GOOD=$((GOOD + 1)); [ $EACH = 1 ] && say "$name: good"
  else
    save "$image" ""
  fi
}
check() {  # check FROM TO
  local f
  mkdir -p "$2"
  for f in "$1"/*.dmg "$1"/*.sparseimage; do [ -e "$f" ] && one "$f" "$2"; done
}
rust() {  # rust "TARGET" TEST VARIABLE=VALUE...
  local target=$1 test=$2 exact=--exact r
  shift 2
  [ "$target" = --lib ] && exact=""
  # shellcheck disable=SC2086
  env APFS_VERSION="$VERSION" RUST_BACKTRACE=0 "$@" cargo test -q -p hfsplus $target "$test" -- --nocapture $exact > "$T/rust.txt" 2>&1
  r=$?
  cat "$T/rust.txt" >> "$LOG"
  grep -v '^$\|^running\|^\.*$\|blocks$\|^test result: ok\|^test ' "$T/rust.txt" | cut -c1-400 | head -40
  [ $r = 0 ] || problem "$test has failed"
}

# ---- containers made by macOS itself ----
new() {  # new NAME SIZE FORMAT: makes an image and mounts its volume
  mkdir -p "$W/samples"
  hdiutil create -quiet -size "$2" -fs "$3" -volname "$1" -layout NONE "$W/samples/$1.dmg" >> "$LOG" 2>&1 || return 1
  attach "$W/samples/$1.dmg" || return 1
  # shellcheck disable=SC2086
  set -- $VOLS
  mounted "$1" && cd "$MP"
}
finish() { local v; cd "$ROOT" || exit 1; for v in $VOLS; do unmounted "$v"; done; detach; }
keep() {  # keep NAME STAGE: a copy of the image as it is now, and a list of what is in it
  sums_of > "$W/samples/$1-$2.txt"; finish; cp "$W/samples/$1.dmg" "$W/samples/$1-$2.dmg"
  attach "$W/samples/$1.dmg"
  # shellcheck disable=SC2086
  set -- $VOLS
  mounted "$1" && cd "$MP"
}
names_sample() {
  local n l
  new "$1" 60m "$2" || { problem "sample $1 could not be made"; return; }
  for l in every none limits characters; do
    mkdir "$l"
    while IFS= read -r n; do : > "$l/$n" || echo "$n" >> "$T/refused.txt"; done < "$W/lists/$l.txt" 2>> "$LOG"
  done
  sums_of > "$W/samples/$1.txt"; finish
}
# Three steps with everything macOS can do with files, in the current folder.
fill_a() {
  local i
  dd if=/dev/urandom of=original bs=4096 count=100 2>/dev/null
  cp -c original clone1; cp -c original clone2; cp -c clone1 clone3; cp original copy
  mkdir folder; for i in 1 2 3; do cp original "folder/$i"; done; cp -cR folder folder-clone
  dd if=/dev/zero of=sparse-end bs=1 count=0 seek=10485760 2>/dev/null
  echo start > sparse-middle; echo end | dd of=sparse-middle bs=1 seek=5000000 conv=notrunc 2>/dev/null
  mkfile -n 20m mkfile 2>> "$LOG"
  echo link > link1; ln link1 link2; ln link1 folder/link3; ln -s link1 symlink; ln -s "$(printf 'x%.0s' $(seq 1 900))" long-symlink
  for i in 1 100 4095 4096 4097 100000; do head -c $i original > "size$i"; done
  echo x > hidden; chflags hidden hidden; echo x > locked; chflags uchg locked; echo x > acl; chmod +a "everyone deny delete" acl
  echo x > attributes; xattr -w com.example.small 1234 attributes; xattr -w com.example.large "$(head -c 3000 original | xxd -p | tr -d '\n')" attributes
  seq 1 40000 > compressed-source; ditto --hfsCompression compressed-source compressed 2>> "$LOG"
  : > empty; cp size100000 truncated; perl -e 'truncate($ARGV[0], 5000)' truncated
  cp size100000 emptied; : > emptied; cp size100 longer; perl -e 'truncate($ARGV[0], 90000)' longer
}
fill_b() {
  echo changed | dd of=clone1 bs=1 seek=100000 conv=notrunc 2>/dev/null; echo changed >> clone2
  echo changed | dd of=original bs=1 seek=200000 conv=notrunc 2>/dev/null
  echo middle | dd of=sparse-end bs=1 seek=4000000 conv=notrunc 2>/dev/null; dd if=/dev/urandom of=mkfile bs=65536 count=3 seek=20 conv=notrunc 2>/dev/null
  mv link2 renamed-link; echo more >> folder/link3; mv folder/1 moved; chflags nouchg locked; echo y >> locked
}
fill_c() {
  rm original clone3 folder/2 link1 sparse-middle renamed-link folder-clone/1
  : > clone2; perl -e 'truncate($ARGV[0], 6000000)' sparse-end; mv symlink folder/; chmod -N acl; rm acl
}
files_sample() {
  local step
  new files 80m APFS || { problem "sample files could not be made"; return; }
  for step in a b c; do "fill_$step"; keep files $step; done
  finish; rm "${W:?}/samples/files.dmg"
}
# Waits until macOS has encrypted or decrypted a volume.
settled() {
  local try
  for try in $(seq 1 120); do
    diskutil apfs list -plist "${1%s*}" > "$T/list.plist" 2>> "$LOG"
    grep -A1 "<key>CryptoMigrationOn</key>" "$T/list.plist" | grep -q "<true/>" || return 0
    sleep 1
  done
  problem "macOS is still encrypting or decrypting after two minutes"
}
# The same files on a volume that is encrypted from the beginning ("new"), after they were written ("later"),
# or that is not encrypted any more ("open").
secret_sample() {
  local name="secret-$1" v c
  # A smaller container cannot have two volumes.
  new "$name" 700m APFS || { problem "sample $name could not be made"; return; }
  # shellcheck disable=SC2086
  set -- "$1" $VOLS
  v=$2; c=${v%s*}
  if [ "$1" = later ]; then fill_a; fill_b; else echo "not encrypted" > open.txt; fi
  sums_of > "$W/samples/$name.$name.after.txt"
  cd "$ROOT" || exit 1
  if [ "$1" = later ]; then
    diskutil apfs encryptVolume "$v" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "$name: macOS does not encrypt it"
    settled "$v"
  else
    diskutil apfs addVolume "$c" APFS Secret -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "$name: no encrypted volume"
    settled "$v"; VOLS="$v ${c}s2"
    mounted "${c}s2" && cd "$MP" && { fill_a; fill_b; [ "$1" = new ] || fill_c; sums_of > "$W/samples/$name.Secret.after.txt"; cd "$ROOT" || exit 1; }
    if [ "$1" = open ]; then
      diskutil apfs decryptVolume "${c}s2" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "$name: macOS does not decrypt it"
      settled "$v"
    fi
  fi
  diskutil apfs list "$c" >> "$LOG" 2>&1
  finish
  gzip -1 -c "$W/samples/$name.dmg" > "$W/report/sample-$name.dmg.gz"
}
# The only volume of an image that was just made becomes an encrypted one, either an empty one that is converted,
# or a new one.
make_secret() {
  local v=${VOLS# }
  cd "$ROOT" || exit 1
  if [ $((SEED % 2)) = 0 ]; then
    diskutil apfs encryptVolume "$v" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "macOS does not encrypt an empty volume"
    settled "$v"
  else
    { diskutil apfs deleteVolume "$v" && diskutil apfs addVolume "${v%s*}" APFS Secret -passphrase "$PASSWORD"; } >> "$LOG" 2>&1 || problem "macOS does not make an encrypted volume"
    VOLS=" $(volumes_now)"
  fi
  # shellcheck disable=SC2086
  set -- $VOLS
  is_secret "$1" || problem "the volume is not encrypted"
  mounted "$1" && cd "$MP"
}
# Copies of a volume while macOS is encrypting or decrypting it, and from before and after that.
halfway() {
  local v k way
  say "In the middle of encrypting and decrypting"; progress "halfway"
  mkdir -p "$W/samples" "$W/m0" "$W/m1"
  new half 700m APFS || { problem "sample half could not be made"; return; }
  # shellcheck disable=SC2086
  set -- $VOLS
  v=$1
  mkdir many; for k in $(seq 1 3000); do echo "$k" > "many/$k"; done
  dd if=/dev/urandom of=large bs=1048576 count=300 2>/dev/null
  sums_of > "$W/m0/list.txt"; cd "$ROOT" || exit 1
  for way in encrypt decrypt; do
    sync; sleep 1; cp -c "$W/samples/half.dmg" "$W/m0/$way-0-before.dmg"
    diskutil apfs "${way}Volume" "$v" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1 &
    for k in $(seq 1 25); do sleep 0.2; cp -c "$W/samples/half.dmg" "$W/m0/$way-$k.dmg"; done
    wait; settled "$v"
    sync; sleep 1; cp -c "$W/samples/half.dmg" "$W/m0/$way-99-after.dmg"
  done
  finish; rm -f "${W:?}/samples/half.dmg"
  rust "--test apfs_for_mac" volumes_halfway_to_encryption APFS_HALFWAY="$W/m0" APFS_FOR_MAC="$W/m1"
  SECRET=1
  check "$W/m1" "$W/m2"
  SECRET=0
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/m2"
  rm -rf "${W:?}/m0" "${W:?}/m1" "${W:?}/m2"
}
# What Apple's checker says about an encrypted volume HFS Drive has nothing to do with.
secret_control() {
  local v how r
  new own 700m APFS || { problem "the control could not be made"; return; }
  # shellcheck disable=SC2086
  set -- $VOLS
  cd "$ROOT" || exit 1
  v="${1%s*}s2"
  diskutil apfs addVolume "${1%s*}" APFS Secret -passphrase "$PASSWORD" >> "$LOG" 2>&1 || problem "macOS cannot make an encrypted volume"
  VOLS="$1 $v"
  mounted "$v" && cd "$MP" && fill_a; finish
  attach "$W/samples/own.dmg"; v=${VOLS##* }; diskutil info -plist "$v" >> "$LOG" 2>&1
  for how in locked unlocked mounted decrypted; do
    case $how in
      unlocked) for v in $VOLS; do unlocked "$v"; done ;;
      mounted) for v in $VOLS; do is_secret "$v" && mounted "$v"; done ;;
      decrypted)
        for v in $VOLS; do is_secret "$v" && diskutil apfs decryptVolume "$v" -user disk -passphrase "$PASSWORD" >> "$LOG" 2>&1; done
        settled "$v"; for v in $VOLS; do unmounted "$v"; done ;;
    esac
    if [ $how = mounted ]; then sudo fsck_apfs -n -l "$DEV"; else sudo fsck_apfs -n "$DEV"; fi > "$T/fsck.txt" 2>&1
    r=$?
    { echo "--- control, $how: result $r"; cat "$T/fsck.txt"; } >> "$LOG"
    say "Control, a volume only macOS has written, $how: result $r $(grep -i "error\|warning" "$T/fsck.txt" | head -1)"
    [ $how = unlocked ] && [ $r != 0 ] && grep -q "$NO_VERDICT" "$T/fsck.txt" && BLIND=1
    [ $how = decrypted ] && [ $r != 0 ] && problem "the checker does not even like what macOS has decrypted"
  done
  finish; rm -f "${W:?}/samples/own.dmg"
  [ $BLIND = 0 ] || say "The checker cannot look into encrypted volumes here. macOS decrypts a copy of each one instead."
}
large_sample() {
  local f="$W/samples/large$1.sparseimage" size=$1 i
  hdiutil create -quiet -size "${size}t" -type SPARSE -fs APFS -volname "Large $size" "$f" >> "$LOG" 2>&1 && attach "$f" ||
    { problem "sample with $size TB could not be made"; return; }
  # shellcheck disable=SC2086
  set -- $VOLS
  mounted "$1" && cd "$MP" || return
  mkdir a; for i in $(seq 1 150); do echo "$i" > "a/$((i % 50))"; sync; done
  for i in 1 2 3 4 5 6 7 8 9; do dd if=/dev/urandom of="b$i" bs=65536 count="$i" 2>/dev/null; done; rm b1 b3 b5
  sums_of > "$W/samples/large$size.txt"; finish
}

volumes_sample() {
  local c
  new volumes 700m APFS || { problem "sample volumes could not be made"; return; }
  # shellcheck disable=SC2086
  set -- $VOLS
  c=${1%s*}
  for i in $(seq 1 300); do echo "one $i" > "$i"; done
  sums_of > "$W/samples/volumes.volumes.after.txt"
  diskutil apfs addVolume "$c" "Case-sensitive APFS" Zwei -quota 100m >> "$LOG" 2>&1 || problem "no second volume"
  VOLS="$VOLS ${c}s2"
  mounted "${c}s2" && cd "$MP" && { for i in $(seq 1 300); do echo "two $i" > "$i"; done; echo x > a; echo y > A; sums_of > "$W/samples/volumes.Zwei.after.txt"; }
  finish
}
# Somebody pulls the stick out of the Mac while it is working. Every copy is what was on it at one moment.
interrupted() {
  local i k g name=cut
  new cut 200m APFS || { problem "sample cut could not be made"; return; }
  [ $SECRET = 0 ] || { name=cut-secret; make_secret; }
  : > "$T/go"
  (
    i=0
    while [ -e "$T/go" ]; do
      i=$((i + 1)); head -c $((RANDOM * 3)) /dev/urandom > "f$((i % 200))"
      case $((RANDOM % 12)) in
        0) rm -f "./f$((RANDOM % 200))" ;;
        1) mv "f$((RANDOM % 200))" "g$((RANDOM % 100))" ;;
        2) cp -c "f$((i % 200))" "h$((RANDOM % 50))" ;;
        3) dd if=/dev/urandom of="large$((RANDOM % 4))" bs=65536 count=$((RANDOM % 200)) ;;
        4) rm -f "./large$((RANDOM % 4))" ;;
        5) sync ;;
        6) echo more >> "g$((RANDOM % 100))" ;;
        7) mkdir -p "d$((RANDOM % 20))" && mv "f$((RANDOM % 200))" "d$((RANDOM % 20))/" ;;
        *) g="grow$((RANDOM % 5))"; dd if=/dev/urandom bs=65536 count=$((RANDOM % 60)) >> "$g"
          [ "$(stat -f %z "$g")" -gt 9000000 ] && perl -e 'truncate($ARGV[0], int(rand(9000000)))' "$g" ;;
      esac
    done
  ) 2>/dev/null &
  for k in $(seq 1 "$2"); do sleep "0.$((RANDOM % 9 + 1))"; cp -c "$W/samples/cut.dmg" "$1/$name-$SEED-$k.dmg" || problem "no copy"; done
  rm -f "${T:?}/go"; wait; finish; rm -f "${W:?}/samples/cut.dmg"
}

# What macOS does on small volumes that get full. HFS Drive has nothing to do with any of this.
control() {
  local n i before after bad
  say "Control: small volumes only macOS has written"
  for n in 8 6 4 3 2 1; do
    new control 12m APFS || { problem "control could not be made"; return; }
    for i in $(seq 1 100); do head -c $((i * 300)) /dev/zero | tr '\0' a > "f$i"; done
    before=$(df -k . | tail -1 | awk '{ print int($4 / 4) }')
    dd if=/dev/urandom of=filler bs=4096 count=$((before - 150 * n)) 2>/dev/null
    finish; attach "$W/samples/control.dmg"
    # shellcheck disable=SC2086
    set -- $VOLS
    mounted "$1" && cd "$MP" || return
    before=$(df -k . | tail -1 | awk '{ print int($4 / 4) }')
    change; sums_of > "$T/control.txt"
    after=$(df -k . | tail -1 | awk '{ print int($4 / 4) }')
    finish; attach "$W/samples/control.dmg"
    # shellcheck disable=SC2086
    set -- $VOLS
    mounted "$1" && cd "$MP" || return
    bad=$(shasum -a 256 -c "$T/control.txt" 2>/dev/null | LC_ALL=C grep -vc ': OK$')
    say "$before blocks free before the work of macOS, $after after it: $bad of $(wc -l < "$T/control.txt" | tr -d ' ') files are different after mounting again"
    finish; rm -f "${W:?}/samples/control.dmg"
  done
}

ROOT=$PWD; START=$SECONDS; NAME="${NAME:-Mac}"
wanted() { case " ${PARTS:-rounds encrypted halfway interrupted control hfs random} " in *" $1 "*) ;; *) return 1 ;; esac; }
result() { say "$GOOD images are good, $BAD problems, $(((SECONDS - START) / 60)) minutes"; }

rounds() {
  local t
  progress "samples of macOS"
  rust "--test apfs_for_mac" names_for_a_mac APFS_FOR_MAC="$W/lists"
  cp mac/characters.txt "$W/lists/"
  : > "$T/refused.txt"; names_sample mac-names APFS; cp "$T/refused.txt" "$W/lists/refused.txt"
  : > "$T/refused.txt"; names_sample mac-names-case "Case-sensitive APFS"
  cmp -s "$T/refused.txt" "$W/lists/refused.txt" || problem "the two kinds of volumes refuse different names"
  cp "$W/lists/refused.txt" "$W/report/"
  files_sample
  volumes_sample
  for t in 2 5; do large_sample $t; done
  cd "$ROOT" || exit 1
  say "samples are ready, $(wc -l < "$W/lists/refused.txt" | tr -d ' ') names refused"
  rust "--test apfs_for_mac" accepted_names APFS_FROM_MAC="$W/lists"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/samples"

  say "Round 1"
  mkdir "$W/r1" "$W/r2"
  rust "--test apfs_for_mac" images_for_a_mac APFS_FOR_MAC="$W/r1"
  rust "--lib" apfs::modify::crafted APFS_FOR_MAC="$W/r1"
  rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/r1" APFS_IMAGES="$W/samples"
  check "$W/r1" "$W/a1"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/a1"

  say "Round 2: the same volumes once more"
  rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/r2" APFS_IMAGES="$W/a1"
  rm -rf "${W:?}/a1" "${W:?}/r1"
  check "$W/r2" "$W/a2"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/a2"
  rm -rf "${W:?}/a2" "${W:?}/r2" "${W:?}/samples"
}

encrypted() {
  local how
  say "Encrypted volumes"
  progress "encrypted samples of macOS"
  mkdir -p "$W/samples" "$W/e1" "$W/e2"
  secret_control
  for how in new later open; do secret_sample $how; done
  cd "$ROOT" || exit 1
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/samples"
  rust "--test apfs_for_mac" images_for_a_mac APFS_FOR_MAC="$W/e1" APFS_ENCRYPTED=1
  rust "--lib" apfs::modify::crafted APFS_FOR_MAC="$W/e1" APFS_ENCRYPTED=1
  rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/e1" APFS_IMAGES="$W/samples"
  SECRET=1
  check "$W/e1" "$W/f1"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/f1"
  rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/e2" APFS_IMAGES="$W/f1"
  rm -rf "${W:?}/f1" "${W:?}/e1"
  check "$W/e2" "$W/f2"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/f2"
  rm -rf "${W:?}/f2" "${W:?}/e2" "${W:?}/samples"
  SECRET=0
}

pulled_out() {
  say "Pulled out of the Mac in the middle of its work$([ $SECRET = 0 ] || echo ", encrypted")"
  mkdir "$W/c0" "$W/c1"
  interrupted "$W/c0" 25
  rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/c1" APFS_IMAGES="$W/c0" APFS_INTERRUPTED=1
  check "$W/c1" "$W/c2"
  rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/c2"
  rm -rf "${W:?}/c0" "${W:?}/c1" "${W:?}/c2"
}

hfs() {
  local i=0 f
  say "HFS+"
  mkdir "$W/h0" "$W/h1" "$W/h2"
  for f in "HFS+" "Journaled HFS+" "Case-sensitive HFS+" "Case-sensitive Journaled HFS+"; do
    i=$((i + 1))
    hdiutil create -quiet -size 40m -fs "$f" -volname "Alt $i" -layout NONE "$W/h0/hfs-$i.dmg" >> "$LOG" 2>&1 || problem "no image with $f"
  done
  rust "--test hfs_for_mac" hfs_images_for_a_mac HFS_IMAGES="$W/h0" HFS_FOR_MAC="$W/h1"
  check "$W/h1" "$W/b1"
  rust "--test hfs_for_mac" hfs_images_from_a_mac HFS_FROM_MAC="$W/b1"
  rust "--test hfs_for_mac" hfs_images_for_a_mac HFS_IMAGES="$W/b1" HFS_FOR_MAC="$W/h2"
  check "$W/h2" "$W/b2"
  rust "--test hfs_for_mac" hfs_images_from_a_mac HFS_FROM_MAC="$W/b2"
  rm -rf "${W:?}/h0" "${W:?}/h1" "${W:?}/h2" "${W:?}/b1" "${W:?}/b2"
}

random() {
  local all
  EACH=0
  while [ $((SECONDS - START)) -lt $((${MINUTES:-0} * 60)) ] && [ $BAD -lt 20 ]; do
    SEED=$((SEED + 1)); SECRET=$((SEED / 2 % 2)); all=""
    [ $SECRET = 0 ] || all="APFS_ENCRYPTED=1"
    say "Random work $SEED $all"; progress "random work $SEED"
    mkdir "$W/c0" "$W/r1" "$W/r2"
    # shellcheck disable=SC2086
    rust "--test apfs_for_mac" random_images_for_a_mac APFS_FOR_MAC="$W/r1" $all
    interrupted "$W/c0" 8
    rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/r1" APFS_IMAGES="$W/c0" APFS_INTERRUPTED=1
    check "$W/r1" "$W/a1"
    rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/a1"
    rust "--test apfs_for_mac" going_on_for_a_mac APFS_FOR_MAC="$W/r2" APFS_IMAGES="$W/a1"
    check "$W/r2" "$W/a2"
    rust "--test apfs_for_mac" images_from_a_mac APFS_FROM_MAC="$W/a2"
    rm -rf "${W:?}/c0" "${W:?}/r1" "${W:?}/a1" "${W:?}/r2" "${W:?}/a2"
  done
}

new version 20m APFS && finish
VERSION=$(od -An -t u8 -j 1384 -N 8 "$W/samples/version.dmg" | tr -d ' '); rm -f "${W:?}/samples/version.dmg"
say "macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m), APFS $VERSION, $(df -h "$W" | tail -1 | awk '{ print $4 }') free"
[ "$VERSION" -gt 0 ] || exit 1
wanted rounds && rounds
wanted encrypted && encrypted
wanted halfway && halfway
wanted interrupted && { pulled_out; SECRET=1; pulled_out; SECRET=0; }
wanted control && control
wanted hfs && hfs
result
wanted random && random && result

if [ $BAD = 0 ]; then
  say "RESULT: ALL GOOD"; progress "$GOOD images are good" success
else
  say "RESULT: $BAD PROBLEMS"; progress "$BAD problems" failure
  exit 1
fi
