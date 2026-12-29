Faster downloads from many big sites, and no more long wait at 100%.

**Faster**

- Many big sites, GitHub and NVIDIA among them, only ever gave Apex one real connection, whatever number you had set. Now every connection is a real one, so sites that limit the speed of each connection can be much faster.
- A few slow connections no longer hold up the end of a download. Connections that are done now help with the last pieces, and one that goes silent is replaced.
- 100% now means finished. Before, 99.5% was already shown as 100%.

**Fixes**

- Apex no longer crashes when it starts right after being force-closed. It waits until Windows is ready.
- With the right-click menu open, the arrow keys and Space no longer reach the list behind it, where they could pause another download.

**Security**

- On Linux, a single faulty message could cut Apex off from the desktop, so notifications or keeping the PC awake could stop working. This is fixed. The 1.2.6 notes said every known problem was fixed, which wasn't right for Linux.
- The libraries Apex is built on are updated.
