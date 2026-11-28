# Typed environments

A Lua host can run a chunk or callback in a table of its own. These annotations tell EmmyLua which public fields are available as bare names. The host still installs the table at runtime.

## Chunks and functions

```lua
---@env (chunk) BuildEnv

---@class BuildEnv
---@field target fun(name: string)
---@field retries integer

target("docs")
retries = 3
```

Put the chunk annotation before the first Lua statement. It overrides a workspace folder rule. To annotate one function, put `@env` directly above its declaration or closure:

```lua
---@env BuildEnv
local function build()
    target("docs")
end
```

Locals and upvalues keep their precedence. Nested closures inherit the surrounding environment. In Lua 5.2 and later, a visible local `_ENV` controls bare-name lookup. Writes use the same field types as reads. A bare call supplies no implicit receiver. Include `_G` or inherit from the `global` type when the host provides those bindings.

## Callbacks

```lua
---@param cb fun()
---@paramenv cb BuildEnv
function run_build(cb) end

run_build(function()
    target("docs")
end)
```

An inline callback inherits the environment from the selected callable signature. A separately defined callback can declare its own requirement with `@env`. EmmyLua checks that the environment the API supplies meets that requirement when both are known.

`@paramenv` is shorthand for a parameter with one documented function type. In an overload, alias, or nested function type, use `[env(...)]` after the parameter list and before the return type:

```lua
---@overload fun(mode: "build", cb: fun() [env(BuildEnv)])
---@overload fun(mode: "cleanup", cb: fun() [env(CleanupEnv)])
function run(mode, cb) end

---@alias Render fun(request: Request) [env(RenderEnv)]: Response
```

When multiple overloads remain possible, the callback body can use members available in all of their environments.

## Workspace defaults and built-in providers

Set directory defaults under `workspace.environments.folders`. Paths are relative to the workspace root. The nearest configured ancestor supplies the default. A string selects a project type, and an object selects a type exported by a named provider:

```json
{
  "workspace": {
    "environments": {
      "providers": {
        "busted": { "source": "builtin:busted", "version": "2.3.0" }
      },
      "folders": {
        "spec/": { "provider": "busted", "type": "BustedEnv" },
        "tools/": "BuildEnv"
      }
    }
  }
}
```

A provider version can be an exact release, a SemVer range covered by the bundled definitions, or the provider's explicit `default` target. A range makes members available when they exist throughout the selected releases. Two provider selections can refer to different releases of the same source. `runtime.version` continues to select the Lua language and standard-library version.

In any environment annotation, `provider("busted", BustedEnv)` selects the named provider explicitly:

```lua
---@env (chunk) provider("busted", BustedEnv)

describe("path", function()
    it("joins segments", function()
        assert.same("a/b", "a" .. "/" .. "b")
    end)
end)
```

Busted 2.3.0 is bundled. Add a folder rule or chunk annotation for every place that should use it.
