# Switching a chat's backend

A person can move a chat they started to another backend, for example when its
subscription runs out mid-task. The backend badge in the chat header opens the
new-agent picker; only the backend is chosen there.

A switch replaces the agent. Each backend keeps its own session, so resume,
settings and token accounting stay single-provider. It never edits or converts
provider session files.

## Flow

`SwitchAgentBackend { backend_kind, launch_profile_id }` arrives on the agent
stream. Refusals (`CommandError`) change nothing.

1. `AgentCompactNotify { status: started, switch_to }` goes to the requesting
   client.
2. The old actor interrupts its turn and answers once it has settled, so two
   agents never work at once. New messages join its queue.
3. A new agent starts with the same name, project, roots, role, owner, access
   mode and Tyde permissions, and the target profile's settings. Its chat opens
   with the old transcript, imported as inherited context so usage is not
   counted twice.
4. Once it has a session and the transcript, the board card, live child agents,
   pin, group, tags and finally the queue move to it.
5. `AgentCompactNotify { status: completed }` retargets the open tab, keeping
   its unsent draft, then the old agent closes. Its session is no longer
   resumable.

If the new agent cannot start, the old one resumes its queue and `failed`
carries the reason. After step 4 begins the chat belongs to the new agent, so
anything that cannot follow is listed in the `completed` message instead.

A second request while one is running is refused and leaves the first alone.

Children move with `AgentParentChanged`. Each saves its own new parent and
reports a failed save in its own chat, so a switch never waits for a child. Backend-native sub-agents live inside
the old provider process and end with it.

## Handoff

The first message names the old transcript file (`<session>.jsonl` in the
transcript store) and how to read it. There is no summary or reader tool: a
provider may be unable to produce a summary when it is out of usage, and
provider compactions are often encrypted. The new agent decides how far back to
read.

## Limits

- Only agents with `AgentOrigin::User` can switch
  (`AgentOrigin::can_switch_backend`). Every other agent is tracked by its
  creator under its agent ID.
- Commands the old backend was running are stopped.
- Pins, groups and tags kept by a different primary host do not follow.
