Your PC stays awake while Apex downloads, an expired link no longer costs you your progress, and security is tighter.

**New**

- Apex keeps your PC awake while it downloads. The screen can still turn off, closing a laptop's lid still puts it to sleep, and on battery some laptops may sleep anyway. This is on by default. Change it in Settings > General > Keep awake.

**Fixes**

- When a link has expired, many sites answer with a sign-in page. Apex used to start the download over and save that page under the file's name. Now it keeps your progress, tells you what happened, and lets you paste a new link to carry on. The browser prompt warns you as well.
- A link to a website's front page, such as https://example.com, is saved as a web page instead of a file called "example.com".

**Security**

- The proxy password is now encrypted on Windows, and other programs can no longer read it while Apex downloads a video. If you move Apex's data to another PC or Windows account, type the password in again.
- When a browser extension asks to connect, Apex says which one it is, and warns you if it isn't the official one from the Chrome or Edge store. Firefox doesn't tell Apex which extension is asking.
- File names can no longer hide what a file really is. Invisible characters that make a program look like a document are removed, and shortcuts and similar files that Windows acts on by itself get ".download" added to their name.
- A video's title can no longer put the file outside the folder you chose.
- A website can no longer pose as your own PC to talk to Apex.
- On Linux, other users of the same computer can no longer read Apex's data.
- The libraries Apex is built on are updated, which fixes every security problem known in them.
