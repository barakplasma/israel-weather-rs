#!/usr/bin/env bash
# Runs inside the Android emulator job: push each tls-check binary to the device and run it
# from `adb shell`, i.e. a plain executable with no app and no JVM. The native build must
# succeed; the rustls result is reported either way.
set -u
dir=crates/tls-check/target
adb push "$dir/tls-check-native" "$dir/tls-check-rustls" /data/local/tmp/ >/dev/null
adb shell chmod +x /data/local/tmp/tls-check-native /data/local/tmp/tls-check-rustls
# A neutral host: ims.gov.il may refuse non-Israeli addresses, which is not a TLS question.
url=${TLS_CHECK_URL:-https://example.com/}
for f in native rustls; do
  for try in 1 2 3 4 5; do  # the emulator's DNS can lag behind boot
    adb shell "/data/local/tmp/tls-check-$f $url 2>&1; echo exit=\$?" | tee "result-$f.txt"
    grep -q 'dns error' "result-$f.txt" || break
    sleep 10
  done
done
{
  echo "### Android emulator: HTTPS from a bare executable"
  for f in native rustls; do echo "- **$f**: \`$(tr '\n' ' ' < result-$f.txt | cut -c1-300)\`"; done
} >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
grep -q '^OK' result-native.txt
