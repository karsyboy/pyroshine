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
The current legacy post commands still run asynchronously; this example does
not change their completion or failure semantics.

See [Configuration](../../docs/CONFIGURATION.md) for the variable definitions.
