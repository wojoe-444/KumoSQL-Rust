# Connect an agent

The KumoSQL MCP server lets an agent ask questions such as “What produces this column?” or “What reads this table?” Give it the project folder you want it to examine.

```sh
kumosql mcp path/to/project --offline
```

Configure that command in your MCP client. If the agent says part of the data is outside its view, you can give the server job SQL or a saved asset index so it can look further.

The [full server guide](../docs/mcp-server.md) includes a client configuration and a list of tools for common questions.
