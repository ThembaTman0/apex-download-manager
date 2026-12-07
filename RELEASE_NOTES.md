Downloads from file hosts that limit connections no longer fail partway.

**Fixes**

- Some file hosts, such as UploadHaven, only allow free users one or two connections at a time and refuse the rest. Apex used to give up on the whole download when that happened, often after just a few percent. Now it drops the refused connections and finishes the file with the ones the host allows. (#74)

**Improvements**

- Apex remembers a host's connection limit for an hour, so the next download from the same site starts at the right number straight away instead of being refused again.
- When a busy server says how long to wait before trying again, Apex now waits that long instead of guessing.
- Properties shows when a server is limiting connections, so fewer connections than your setting is no longer a mystery.

**Under the hood**

- The crash-resume test now also runs against a simulated file host that refuses extra connections, on every engine change.
