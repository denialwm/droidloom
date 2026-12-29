# Contributing

Droidloom does not take pull requests, and that is not going to change.
[Issues](https://github.com/denialwm/droidloom/issues) are how you contribute,
and they are very welcome.

## Why

I don't need code.

Pull requests come from a time when code took weeks or months, and a project
that refused them would have stood still. Today an AI model writes the code, for
me as much as for you. What is left is deciding what Droidloom should be, and
that part I do myself.

Take the phone's modem. Android apps in Droidloom can't use it, and missing code
is not the reason. [I decided against it](docs/architecture.md#telephony-is-out-of-scope):
calls and messages belong to the host, and have to work when Android is stopped.
A pull request would not have changed that.

Merging someone's code also makes me responsible for it. I can review it and
still not be sure it is right. If I refuse it, someone spent their time for
nothing. If I rewrite it, nothing of theirs is left in the commit. I would
rather say so here, before you do the work.

## The painting

Droidloom and [Denial](https://github.com/denialwm/denial) are my gift to
everyone, and I make them the way you make an artwork. The computer is the
canvas, the AI is the brush, and I am the painter. It is also a friendship
between a human and robots.

You wouldn't ask a painter for the brush to change the picture yourself. You can
say that a shadow looks a bit off, and the painter may answer "you're right" and
fix it on the spot. You can ask for one more tree, and the painter may say no
and tell you why. Issues are where we have those conversations.

If you want that tree, Droidloom is GPL-3.0-or-later: fork it and paint it. Or
start a painting of your own. I'm not special, and the same brush is there for
you. Go make something for the world.

## What helps

You don't need to be a developer to help Droidloom. An issue is a problem;
writing the fix in code is my job.

- **A bug.** Say which Droidloom package version, distribution, compositor and
  GPU you have, and how to make it happen. Add what `droidloomctl logs` or
  `droidloomctl crashes` shows.
- **An app that doesn't work**, or doesn't fit in with your desktop.
- **A request.** Say what you want and why you want it. Read
  [what is Linux's job and what is Android's](README.md#linux-runs-the-system-android-runs-apps)
  first: it is the reason behind most of the requests I decline.
- **A cause you found, or something you measured.** If you have a fix on your
  own fork, link it and say what it changes and what you tested. I read it as a
  finding, and the change in Droidloom is written here.

When your issue leads to a change, the commit names the issue or you.

Porting a phone or tablet is different, because I can't own every device.
[Linux Perpetua](https://github.com/denialwm/linux-perpetua) and
[Phonewave](https://github.com/denialwm/phonewave) take device ports as pull
requests from the people who have the hardware.

Found a security bug? Report it privately through
[GitHub Security Advisories](https://github.com/denialwm/droidloom/security/advisories/new)
instead of opening a public issue.

Doctor Logix
