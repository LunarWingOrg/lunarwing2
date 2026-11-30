# Release Notes for LunarWing v2.2.3.0

**Draft**

## Channel compatibility

- **Group conversations require explicit metadata (WI#939).** Shared-conversation
  detection now accepts `chat_type: "group" | "channel" | "supergroup"` and XMPP
  `groupchat`; it no longer infers group-ness from a channel name ending in
  `-relay`. No bundled channel relies on that suffix rule. A tenant-installed
  custom `*-relay` channel that leaves its messages unstamped is now treated as
  private, disabling its shared-conversation approval, private-only tool, and
  tool-image gates. Stamp `chat_type: "group"` on room messages and
  `chat_type: "private"` on direct messages before upgrading. If an unstamped
  message still arrives on a custom `*-relay` channel, LunarWing logs a warning
  once per channel with this remediation; processing continues with the private
  default rather than refusing the message.
