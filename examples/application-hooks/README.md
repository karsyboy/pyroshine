# Application launch environment example

`print-environment.sh` prints only the documented launch variables and the
requested phase. It does not modify the host, application, or configuration.
Use an absolute path to the script and configure journal output to see it.
Do not assign secrets to the documented metadata variable names.

Add the following fields to an existing Game Mode application or application
scanner entry (replace the example path):

```toml
pre_command = [["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "start"]]
post_command = [["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "stop"]]
stdout = "journal"
stderr = "journal"
```

Launch and stop the application. The same application ID, catalog identity,
session UUID, requested mode, client metadata and HDR request should appear
in both phases. Disconnect and
resume without stopping the application should not produce new launch output.
Legacy post commands are awaited before the session is idle. Alternatively, use
paired preparation instead of the two independent commands:

```toml
prep_command = [
  { do = ["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "start"], undo = ["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "stop"] },
]
```

Put this in an existing Game Mode application or scanner (alongside
`stdout = "journal"` and `stderr = "journal"`). Do and Undo use the same
launch snapshot. With several pairs the Do operations run in order, and only
completed pairs have their Undo run, in reverse order. A disconnect/resume does
not run either phase. Do not configure both examples together unless you want
both sets of commands to run.

See [Configuration](../../docs/CONFIGURATION.md) for the variable definitions.
