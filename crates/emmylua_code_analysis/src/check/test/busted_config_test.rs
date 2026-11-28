use emmylua_parser::{LuaAstNode, LuaLocalStat};
use lsp_types::NumberOrString;
use tokio_util::sync::CancellationToken;

use crate::{DiagnosticCode, Emmyrc, VirtualWorkspace};

const BUSTED_CHUNK: &str = "---@env (chunk) provider(\"busted\", BustedEnv)\n";

fn busted_config() -> Emmyrc {
    serde_json::from_value(serde_json::json!({
        "workspace": {"environments": {"providers": {
            "busted": {"source": "builtin:busted", "version": "2.3.0"}
        }}}
    }))
    .expect("provider config")
}

fn codes(ws: &mut VirtualWorkspace, path: &str, source: &str) -> Vec<String> {
    let id = ws.def_file(path, source);
    ws.analysis
        .diagnose_file(id, CancellationToken::new())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|diagnostic| match diagnostic.code {
            Some(NumberOrString::String(code)) => Some(code),
            _ => None,
        })
        .collect()
}

#[test]
fn busted_provider_resolves_globals_and_luassert_modules() {
    let mut ws = VirtualWorkspace::new_with_config(busted_config());
    let source = format!(
        r#"{BUSTED_CHUNK}
        local match = require("luassert.match")
        local spy = require("luassert.spy")
        describe("suite", function()
            before_each(function() end)
            it("works", function()
                assert.are.same({{ 1 }}, {{ 1 }})
                assert.is_true(true)
                local s = spy.new(function() end)
                s()
                assert.spy(s).was.called(1)
                assert.is_truthy(match.is_string())
            end)
        end)
    "#
    );
    let result = codes(&mut ws, "spec/suite.lua", &source);
    for code in [
        DiagnosticCode::UndefinedGlobal,
        DiagnosticCode::UndefinedField,
        DiagnosticCode::UnresolvedRequire,
    ] {
        assert!(
            !result.iter().any(|value| value == code.get_name()),
            "{result:?}"
        );
    }
    let ordinary = codes(
        &mut ws,
        "spec/unconfigured_spec.lua",
        "describe('suite', function() end)",
    );
    assert!(
        ordinary
            .iter()
            .any(|code| code == DiagnosticCode::UndefinedGlobal.get_name())
    );
}

#[test]
fn reloading_config_removes_the_provider_definitions() {
    let mut ws = VirtualWorkspace::new_with_config(busted_config());
    let source = format!("{BUSTED_CHUNK}describe('suite', function() end)");
    let id = ws.def_file("entry.lua", &source);
    let old = ws.analysis.semantic_model(id);
    assert!(old.type_from_name("BustedEnv").is_ref());
    assert!(old.module_file_of("luassert").is_some());

    ws.analysis.update_config(Emmyrc::default().into());
    ws.analysis.clear_non_std_workspaces();
    ws.analysis
        .add_main_workspace(ws.virtual_url_generator.base.clone());
    let files = ws.analysis.add_environment_provider_workspaces();
    ws.analysis.reload_workspace_files(files, Vec::new());

    let result = codes(&mut ws, "entry.lua", &source);
    assert!(
        result
            .iter()
            .any(|code| code == DiagnosticCode::AnnotationUsageError.get_name())
    );
    let id = ws.def_file("plain.lua", "local assert = require('luassert')");
    assert!(
        ws.analysis
            .semantic_model(id)
            .module_file_of("luassert")
            .is_none()
    );
}

#[test]
fn scoped_luassert_assertions_narrow() {
    let mut ws = VirtualWorkspace::new_with_config(busted_config());
    let file = ws.def(&format!(
        r#"{BUSTED_CHUNK}
        ---@return integer|false|nil
        local function maybe() end

        ---@return_overload true, string
        ---@return_overload false, integer
        local function parse() end

        local a = maybe()
        assert.truthy(a)
        local ra = a

        local b = maybe()
        assert.is_not_nil(b)
        local rb = b

        local c = maybe()
        assert.is_nil(c)
        local rc = c

        local ok, value = parse()
        assert.is_true(ok)
        local rv = value

        local ok2, value2 = parse()
        assert.is_false(ok2)
        local rv2 = value2

        local d = maybe()
        assert.is_not.truthy(d)
        local rd = d

        local e = maybe()
        local _ = assert.truthy(e)
        local re = e

        local luassert = require("luassert")
        ---@type string?
        local s
        luassert.is_not_nil(s)
        local rs = s
    "#
    ));
    for (name, expected) in [
        ("ra", "integer"),
        ("rb", "integer|false"),
        ("rc", "nil"),
        ("rv", "string"),
        ("rv2", "integer"),
        ("rd", "integer|false|nil"),
        ("re", "integer|false|nil"),
        ("rs", "string"),
    ] {
        let expected_type = ws.ty(expected);
        let model = ws.analysis.semantic_model(file);
        let value = model
            .chunk()
            .unwrap()
            .descendants::<LuaLocalStat>()
            .find(|stat| {
                stat.get_local_name_list().any(|local| {
                    local
                        .get_name_token()
                        .is_some_and(|token| token.get_name_text() == name)
                })
            })
            .unwrap()
            .get_value_exprs()
            .next()
            .unwrap();
        assert_eq!(
            model.type_of_expr(value.get_syntax_id()),
            expected_type,
            "{name}"
        );
    }
}
