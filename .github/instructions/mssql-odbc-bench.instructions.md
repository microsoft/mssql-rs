---
description: "Use when changing the Windows ODBC performance-lab PowerShell scripts."
applyTo: "mssql-odbc-bench/perf-lab/*.ps1"
---

# Windows ODBC performance-lab scripts

- For ODBC registry snapshot/restore changes, test through a unique scratch key under
  `HKCU` rather than modifying machine registrations. Cover both an existing alias and
  an initially absent alias. The existing case should include overwritten and missing
  values, an extra custom value, and a sibling entry; assert exact values and key
  existence after restore. The absent case should start without the `ODBC Drivers` key
  while retaining a sibling driver key; assert that new empty keys are removed and the
  sibling remains unchanged. Also cover keys that pre-exist with no values: a fixture that
  populates every pre-existing key cannot detect a lost existence snapshot, because restored
  values keep the key non-empty. Assert those keys remain present and empty, and mutate each
  existence flag to `$false` to confirm the test fails.
- Snapshot registry values with their raw data and `RegistryValueKind`, and restore both.
  `Get-ItemProperty` expands `%VAR%` in `REG_EXPAND_SZ` values, and writing a value without
  its kind turns it into `REG_SZ`. Read with `GetValue(..., DoNotExpandEnvironmentNames)` and
  `GetValueKind`. Include an expandable string plus non-string values in the restore test, and
  assert the raw data and kind after restore.
