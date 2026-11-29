# Release Notes for LunarWing v2.2.3.0

**Draft**

## Channel compatibility

- **Group conversations require explicit metadata (WI#939).** Shared-conversation
  detection now accepts `chat_type: "group" | "channel" | "supergroup"` and XMPP
  `groupchat`; it no longer infers group-ness from a channel name ending in
  `-relay`. No bundled channel relies on that suffix rule. A tenant-installed
  custom `*-relay` channel that leaves its messages unstamped now loses its
  room-only memory/profile exclusions and approval/tool/image gates. Stamp
  `chat_type: "group"` on room messages and `chat_type: "private"` on direct
  messages before upgrading.
