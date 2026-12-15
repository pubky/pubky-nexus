# ADR 0004: Index Every User by Their Key

## Status

Proposed — 2026-12-09

This records what we want to do and why. How it is built is still open (see Open Questions).

## Context

Today Nexus indexes in two ways. It reads the main homeserver as one feed that covers
every user on it, and it reads every other homeserver user by user. Both do the same
job, but each has its own rules for keeping its place, handling failures and checking
what a homeserver sends. Every rule is written, tested and fixed twice.

The feed is the weaker of the two:

- A feed with one shared position can skip an event for good when two users write at
  the same moment. Reading user by user, each with their own position, doesn't have
  this problem.
- Because the main homeserver uses the feed, it has its own settings, its own schedule
  and its own exceptions throughout the indexer.

## Decision

Nexus stops reading the main homeserver as one feed. It keeps a single list of the
users it knows about, each one a key, and indexes them all the same way, whatever
homeserver they live on.

1. **Remove the feed reading entirely**, along with everything that only existed to
   support it.
2. **Read every known user on their own**, all at the same time. Each user has a task
   that asks their homeserver what is new, indexes it, remembers where it stopped and
   waits before asking again. A user with nothing new is asked less and less often,
   down to once every few minutes.
3. **Keep it fair.** No single user or homeserver can hold up the others. A user with a
   lot of new content is read in parts, one after the other, and nobody waits for them.
   A user whose homeserver stops answering is asked less and less often, then tried
   again.
4. **Start from a seed.** A new Nexus starts from a short list of users chosen by the
   operator, plus the moderator account.
5. **Grow by reference and on request.** A new user is added when indexed content
   points at them (a follow, a tag, a mention, a reply), or when an app asks Nexus to
   index them. Both already happen today.
6. **Switch over without re-reading history.** An existing Nexus already knows where it
   stopped on the main homeserver. Every user there starts from that point, so nothing
   is indexed twice and no old notifications are sent again.

## Consequences

### Positive ✅

- One way of reading and one set of rules, so there is less to maintain and test.
- No event is skipped because two users wrote at the same moment.
- The main homeserver is no longer a special case, and a user moving to another
  homeserver is normal operation.

### Negative ❌

- New posts can take a little longer to show up. Today a post on the main homeserver
  appears within a few seconds. After the change it appears when its author is next
  asked: within a few seconds for a user who has been writing, and up to a few minutes
  for one who had been quiet.
- The main homeserver gets more requests, because Nexus asks about each user separately
  instead of reading one feed.
- New accounts have to be found. Today Nexus notices a new account on the main
  homeserver by itself. After the change, it is found when someone interacts with it or
  when its app tells Nexus about it. Pubky App already does this. Accounts Nexus already
  knows stay indexed.

### Neutral ⚠️

- Each user's own content still arrives in the order they wrote it. Between two users,
  it arrives in the order Nexus visits them, so a reply can briefly arrive before the
  post it answers, as already happens for users on other homeservers.
- A draft ran in a test setup next to the current feed reading, with the same content
  written to both. It caught up in about half the time. The results matched, apart from
  the ordering above and an existing timing problem in Nexus that shows up more often
  when many users are indexed at once. That problem should be fixed as part of this work.

## Open Questions

- **Whether to cap how many users are read at once.** The first version has no cap but
  the database connections the reads share. A cap decides how much load each homeserver
  sees.
- **Whether the main homeserver can take the extra requests.** Its operators should
  agree.
- **How apps other than Pubky App get new accounts indexed.**
- **Whether to keep the limit on how many homeservers Nexus follows.** It stops anyone
  from flooding Nexus with accounts on untrusted homeservers. The first version has
  none and reads every homeserver that is not blacklisted; whether it comes back is
  open. Against such a flood an operator can limit how many users are read, which
  keeps the most trusted ones. No limit is set by default.
- **How the switch-over is done** on a running Nexus.

## Alternatives Considered

### Keep both ways of reading

The state today: every rule stays written twice, and the feed can still skip events.

### Asking about many users in one request

One busy user could take the whole answer and leave the others waiting, and one bad
user could make the request fail for everyone. So Nexus asks about one user at a time.

### Going through the users in rounds, several at a time

A round is as slow as its slowest users, and a user with new content waits for the
round to come back to them. A task per user needs no round, and stays fair without a
limit on how many users are read at once.

### Later, not part of this decision

- Use the homeserver's planned "all users" read where it is available.
- Keep connections open so new content arrives within seconds.
