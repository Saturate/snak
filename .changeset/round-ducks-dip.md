---
default: none
---

#### Opt-in logging of incoming-call pushes

SNAK_CALL_PUSH=1 registers for call notifications and logs their field names, to learn the shape before building ringing. SNAK_CALL_DUMP=<dir> also saves each call push, unzipped, to its own owner-only file in that directory.
