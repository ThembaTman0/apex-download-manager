Resume follows your queue order, small files stay in the browser, and missing files are easier to deal with.

**Fixes**

- Resume All, Retry Failed and resuming a selection now start downloads in queue order, instead of newest first. (#75)
- Apex only remembers a host's connection limit when the server actually refuses a connection, so a brief Wi-Fi drop no longer slows a site down for an hour. Each new download from that host also tries one extra connection, so a host that allows more gets noticed on its own. (#74)
- The progress window no longer sits under the "Download complete" notification in the same corner.
- Opening a download whose file was moved or deleted now says so plainly, instead of showing a Windows error code. Show in Folder opens the folder it was saved to.

**New**

- Small files stay in the browser. Downloads under 2 MB are left to the browser, which saves them faster than an approval prompt. Change the limit or turn it off in Settings > Browser > Small files. "Download with Apex" from the right-click menu always uses Apex.
- Shift+click selects every download between two rows.
- Right-click a download whose file is missing to Download Again or Remove from List.
- Ctrl + and Ctrl - zoom the window, Ctrl 0 resets it. Apex remembers the zoom.

**Improvements**

- Error messages now hide themselves once you've had time to read them, and wait while your mouse is on them or Apex is in the background.
- The error message sits neatly inside the window and its close button is easier to hit.
