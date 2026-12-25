Test-only minisign keys and fixtures for cari-update. These keys are NOT the release
key: test.key is unencrypted and public, so nothing it signs may ever be trusted.

The keys are Ed25519 (`minisign -G -E -W`). minisign 2.x makes SLH-DSA keys without
-E, which cari-update cannot verify.

  minisign -S -s test.key -m payload.bin -x payload-1.2.0.minisig -t "cari 1.2.0 x86_64-pc-windows-gnu"
  (payload-0.0.9.minisig: the same with 0.0.9; payload-legacy.minisig: add -l;
  payload-other-key.minisig: a second key that was thrown away.)

latest.json is a trimmed GitHub "latest release" response with made-up values.
captive.html stands for a captive-portal page served instead of the JSON.
