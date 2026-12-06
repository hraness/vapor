# Example plugins

Each folder here is a complete plugin. To try one, copy it into your plugins folder:

```bash
cp -R examples/plugins/notify-needs-you ~/.config/vapor/plugins/
vapor plugin ls
```

`vapord` watches the plugins directory and loads the copied manifest within 1 to 2 seconds. Edit the script in place; the next invocation runs the updated file.

| Example | Kind | What it does |
| --- | --- | --- |
| [`notify-needs-you`](notify-needs-you) | `task_lifecycle` event | Shows a desktop notification when a session is waiting on you or has ended. |
| [`project-prefix-namer`](project-prefix-namer) | `name_task` capability | Names sessions `project · topic`. Replaces the built-in namer while it is installed. |
| [`session-journal`](session-journal) | `task_lifecycle` event | Keeps a dated log of what each session did and when. |

[docs/extensions.md](../../docs/extensions.md) describes events, capabilities, and the environment a plugin runs in.
