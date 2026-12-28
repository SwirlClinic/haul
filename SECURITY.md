# Reporting a security problem

Haul fetches files from servers it does not control and writes them to your disk, so a
mistake here can matter. If you find one, please report it privately first:

1. Open the repository's **Security** tab on GitHub.
2. Choose **Report a vulnerability** and describe what you found.

Please do not open a public issue for anything that could put people who use Haul at risk
until it is fixed.

Especially worth reporting:

- a server, page or playlist that makes Haul write outside the chosen folder, overwrite an
  existing file, or pick a misleading file name;
- anything that sends a site session, cookie or `user:password@` address to a host other than
  the one it belongs to;
- a way for the interface to reach the network, the file system or a command it was not given;
- a download that is reported as finished or verified when its contents are wrong.

Ordinary bugs (a site that changed its page, a server Haul handles badly) are welcome as
normal issues.

Haul is at version 0.1 and maintained by one person in spare time. There is no bounty and no
guaranteed response time.
