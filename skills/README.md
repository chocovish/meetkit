# The MeetKit skill

A skill teaches an AI coding assistant something it doesn't know. With this one it can add video meetings, webinars and
recording to **your** app: it looks at your framework and your login, writes the token route and the meeting page, and
checks that they work.

## Install it

**Claude Code,** in any project:

```
/plugin install meetkit --marketplace chocovish/meetkit
```

In versions before 2.1.275, use `/plugin marketplace add chocovish/meetkit` and then `/plugin install meetkit@meetkit`.

**Other assistants that read skills,** such as Codex and Cursor, with [`npx skills`](https://github.com/vercel-labs/skills)
(Node 22.20 or newer):

```sh
npx skills add chocovish/meetkit --skill meetkit
```

**By hand:** copy the folder [`skills/meetkit`](meetkit) to `.claude/skills/meetkit` in your project, or to
`~/.claude/skills/meetkit` for all of them.

## Use it

Just say what you want. For example:

- *Add video meetings to this app with MeetKit. The person who created the project is the host.*
- *Record every meeting to our S3 bucket and show the video on the project page when it's ready.*
- *Add a waiting room, and let the host admit people.*
- *Build a webinar page with questions and polls.*
- *People join, but they don't see each other. Find out why.*

The assistant uses the skill when it fits. To call it yourself in Claude Code, type `/meetkit:meetkit`, or `/meetkit` if
you copied the folder.

You need a MeetKit server. For your own computer the assistant starts one with Docker. For everyone else, see
[deployment](../docs/deployment.md).

## Prefer to do it yourself?

[Your first meeting](../docs/getting-started.md) takes ten minutes.
