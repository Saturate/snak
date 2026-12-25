---
default: patch
---

Calls can now agree their encryption keys in a DTLS handshake on the media path, which is how Teams sets up calls. Before, Snak could only use keys sent in the call setup and turned down calls that offered DTLS alone. The other side's certificate must match the fingerprint it announced, or the call ends without sending any audio. Calls that send keys in the call setup work as before.
