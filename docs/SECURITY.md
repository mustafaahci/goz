# Security

## Trust model

goz has the same trust model as Everything. Stated plainly:

- The daemon runs **elevated** and builds its index from a raw NTFS MFT read, which bypasses per-file NTFS ACLs. The index therefore contains the name, size, and timestamps of every file on every tracked volume, regardless of who can normally read them. exFAT and FAT32 volumes, indexed only when the user chose them, are read through the filesystem instead; they have no ACLs to bypass.
- The index of an exFAT or FAT32 volume is saved to `%SystemRoot%\Logs\goz\index`, in files only administrators and SYSTEM can read, as it lists every name on the disk. gozd refuses a folder there that someone else made, and treats the files as untrusted input when it reads them. With `search_offline_fat_volumes` on, every local user can also find the names on such a disk after it was taken away; it is off by default.
- The service runs as Local System from `C:\Program Files\goz\gozd.exe`, where the installer puts it, or `gozd install` copies it from wherever it was downloaded or built. The installer offers no other folder. Only administrators can write under Program Files, so no other program can replace the binary the service starts. The folder comes from Windows' known-folder store, not from the `ProgramFiles` environment variable, which the user installing it could have changed.
- The query pipe (`\\.\pipe\goz-v1`) grants **Authenticated Users** read/write, so any authenticated local user can query the index. It exposes only that metadata, never file contents. On a shared machine, treat filenames as visible to all local users.
- Any such user can also keep the daemon busy. A query searches each volume for at most 10 s, under a lock the index's updates and the other queries wait for, and stops sooner when its client disconnects with no further request pending, so one user's queries delay the rest by seconds at a time, not minutes.
- Conversely, the client verifies the pipe server's owner SID is Local System or the built-in Administrators group before sending anything, and fails closed. A non-elevated process cannot squat the pipe name and impersonate the daemon. The `--insecure-no-server-check` flag opts out of that check and is a development escape hatch only.

## Reporting a vulnerability

Please report security issues privately rather than opening a public issue, using GitHub's [private vulnerability reporting](https://github.com/mustafaahci/goz/security/advisories/new) (the "Report a vulnerability" button under the repository's Security tab). You will get an acknowledgement, and a fix or mitigation plan once the report is confirmed.
