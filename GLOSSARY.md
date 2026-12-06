# bt — Better Together

A shared radio: listeners in different places hear the same songs at the same time, from a queue they build together out of YouTube links.

## Language

**Song**:
A YouTube video, identified by its video ID.
_Avoid_: Track, video

**Artist**:
Who a Song is credited to: the artists YouTube names, or otherwise the channel that published it. A Song can have several.
_Avoid_: Author, channel, uploader

**Album**:
The release YouTube says a Song belongs to, if any.

**Queue**:
The ordered, shared list of Entries every Listener sees and plays from.
_Avoid_: Playlist

**Entry**:
One place in the Queue that refers to a Song; the same Song can appear in several Entries.
_Avoid_: Track, item

**Current entry**:
The Entry the Radio is broadcasting (or would be, if paused); there is none when the Radio is idle.
_Avoid_: Now playing

**Radio**:
The single continuous broadcast every Listener hears; it never stops, it falls silent when paused or idle.
_Avoid_: Player, station

**Listener**:
A person with a browser connected to the Radio.
_Avoid_: User, client

**Play**:
One Listener hearing one Entry, from when they start hearing it until it ends or they leave. A Listener's Plays are their listening history.
_Avoid_: Stream, session

**Tuned in**:
A Listener whose browser is playing the Radio. A Listener can tune out (stop hearing it) and tune back in, always at the live moment, never where they left off.
_Avoid_: Local pause

**Operator**:
The person who runs bt on a host and sets its configuration; not necessarily a Listener.
_Avoid_: Admin, owner

**Jump**:
A Listener's action that moves the Radio to another Song, to another place in the Current entry, or to silence. Next, prev, seek, and removing the Current entry can cause a Jump.
_Avoid_: Skip

**Access link**:
The personal link that lets one invited person into the Radio; anyone without one is turned away.
_Avoid_: Invite link, magic link, token
