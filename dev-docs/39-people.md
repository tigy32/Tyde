# People on a shared host

Several people can use one Tyde host. A host may keep a list of people; a device
may join one of them. Joining is what turns the feature on, separately for each
device.

## Opt-in rules

- Tyde never creates a person or joins a device by itself, and never prompts.
- A device without a membership renders exactly as if people did not exist: its
  own view settings, no avatars, and alerts for every chat. Chats it starts are
  unassigned.
- Leaving returns the device to its own saved settings.
- Avatars and the filter appear once this device joined a person and the host
  has at least two.

People organize a shared host. They are not accounts: every connected device can
see and change everything, as before.

## State

`~/.tyde/profiles.json` holds the people, each person's saved view, and which
devices joined. One thread owns the file; an unreadable file is kept untouched,
reported as `load_error`, and refuses changes. A chat's owner is stored with its
session and published on its agent payloads.

A desktop identifies itself with a generated ID in `Hello`, and does not connect
if it cannot read that ID; a phone is its pairing. Each connection receives `ProfilesState`, a full snapshot that differs
only in `membership`, in its bootstrap and after every change. Clients send
`ProfileCommand` and wait for the next snapshot; they never predict it.

`protocol/src/profiles.rs` holds the display rules both clients use:
`shows_chat_of`, `shows_project`, `owner_mark`, `project_rank`. Without a
membership every rule is neutral.

## Ownership

- A chat belongs to the person whose device started it. Sub-agents, native
  helpers and resumed chats follow their parent or saved session.
- An unassigned chat becomes the sender's when they message it from a joined
  device.
- Assigning any chat in a tree assigns the whole tree.
- A live agent saves its own new owner, then every client sees it. If saving
  fails, the old owner stays and the person who asked gets the error. If the
  agent closes first, the host saves the owner with the closed chat. Sub-agents
  spawned meanwhile already get the new owner.
- Swarm members and the Tychat agent work for the host and have no owner.
- A project shows for a person who created it or owns a chat in it or in one of
  its workbenches.
- An owned chat alerts phones of its owner and phones that joined nobody.
- `tyde_board_read` reports people and owners to agents.

## What follows a person

Person filter, hidden projects, hidden board lanes, project order, pins,
collapsed project folders and sidebar switches. `ProfileViewUpdate` changes one
setting at a time so two devices cannot overwrite each other. Theme, fonts,
panel sizes, tabs, drafts and custom agent groups stay on the device. The
sidebar is one list for all hosts, so its switches come from the first joined
host.
