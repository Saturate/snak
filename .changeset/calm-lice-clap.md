---
default: minor
---

#### Images are cached on disk

Images load from a disk cache across restarts instead of downloading again. The cache is trimmed to 200 MB at sign-in (#21).
