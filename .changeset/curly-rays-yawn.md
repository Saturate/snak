---
default: patch
---

The sound test call now goes to Teams the way the Teams web client places it: the sound test bot joins once Teams has accepted the call, and the call is acknowledged the way Teams expects. Calls to a person changed too: the person is now invited in the request that starts the call, as the rusty-teams client does, instead of in a second request. No recording of the web client calling a person exists yet, so calling a person is still untested against Teams.
