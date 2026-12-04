---
default: patch
---

#### Missed messages show up after a push gap

When Teams reports it dropped push notifications, Snak now refetches the conversation list and the open conversation, so messages from the gap show up instead of waiting for the next poll.
