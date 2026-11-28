use crate::resources::environment::VersionGuard;
use emmylua_parser::{BinaryOperator, LuaIfClauseStat, LuaIfStat, LuaLiteralToken};
use emmylua_parser::{
    LuaAstNode, LuaCallArgList, LuaCallExpr, LuaClosureExpr, LuaDocEnvSpec, LuaDocType, LuaExpr,
    LuaSyntaxId, VisibilityKind,
};
use rowan::TextSize;
use semver::Version;

use crate::{
    EmmyrcFolderEnvironment, LuaType, MemberInfo,
    semantic_db::{def::DeclKind, facts::EnvironmentSpec},
};

use super::{SemanticModel, type_eval::expand_alias_generic};

impl SemanticModel<'_> {
    pub(crate) fn apply_parameter_environment(
        &self,
        signature: &crate::Signature,
        name: &str,
        ty: LuaType,
    ) -> LuaType {
        let Some((_, spec, _)) = signature.docs.as_ref().and_then(|docs| {
            docs.param_environments
                .iter()
                .find(|(param, _, _)| param == name)
        }) else {
            return ty;
        };
        let LuaType::DocFunction(function) = &ty else {
            return ty;
        };
        if function.environment().is_some() {
            return ty;
        }
        let environment = self.model_for(signature.file_id).project_environment(spec);
        LuaType::DocFunction(std::rc::Rc::new(
            (**function).clone().with_environment(Some(environment)),
        ))
    }

    pub(crate) fn project_environment(&self, spec: &EnvironmentSpec) -> LuaType {
        if let Some(provider) = &spec.provider {
            return self.provider_environment(provider, &self.doc_environment_name(spec.ty));
        }
        let name = self.doc_environment_name(spec.ty);
        if !name.is_empty() {
            if let Some(provider) = self.db().active_environment_provider(self.file_id()) {
                let ty = self.provider_environment(provider, &name);
                if !ty.is_unknown() {
                    return ty;
                }
            }
            if self.resolve_type_def(&name).is_none() {
                let mut candidates = self
                    .db()
                    .environment_providers
                    .keys()
                    .map(|provider| self.provider_environment(provider, &name))
                    .filter(|ty| !ty.is_unknown());
                if let Some(first) = candidates.next() {
                    return if candidates.all(|ty| ty == first) {
                        first
                    } else {
                        LuaType::Unknown
                    };
                }
            }
        }
        self.project_doc_type(self.file_id(), spec.ty, &[])
    }

    pub(crate) fn environment_annotation_error(
        &self,
        annotation: &LuaDocEnvSpec,
    ) -> Option<String> {
        let spec = EnvironmentSpec::from_doc(annotation.clone())?;
        if let Some(provider) = &spec.provider {
            if let Some(error) = self.db().environment_provider_errors.get(provider.as_str()) {
                return Some(format!("environment provider {provider:?}: {error}"));
            }
            if !self
                .db()
                .environment_providers
                .contains_key(provider.as_str())
            {
                return Some(format!(
                    "unknown environment provider selection {provider:?}"
                ));
            }
            if self.doc_environment_name(spec.ty).is_empty() {
                return Some(
                    "a provider selector requires the name of an exported environment type"
                        .to_owned(),
                );
            }
        }
        let ty = expand_alias_generic(self, &self.project_environment(&spec));
        let is_table = |ty: &LuaType| {
            ty.is_table()
                || matches!(ty, LuaType::Object(_))
                || match ty {
                    LuaType::Ref(id) | LuaType::Def(id) => self
                        .type_def_of(id)
                        .is_some_and(|def| matches!(def.kind, crate::TypeDefKind::Class)),
                    LuaType::Generic(generic) => self
                        .type_def_of(&generic.get_base_type_id())
                        .is_some_and(|def| matches!(def.kind, crate::TypeDefKind::Class)),
                    LuaType::TplRef(_) => true,
                    _ => false,
                }
        };
        if match &ty {
            LuaType::Union(union) => union.iter().all(is_table),
            _ => is_table(&ty),
        } {
            None
        } else {
            Some("environment must resolve to a table type. Qualify the type if multiple providers export it.".to_owned())
        }
    }

    fn doc_environment_name(&self, syntax: LuaSyntaxId) -> String {
        self.syntax_tree()
            .and_then(|tree| syntax.to_node_from_root(&tree.get_red_root()))
            .and_then(LuaDocType::cast)
            .and_then(|ty| match ty {
                LuaDocType::Name(name) => name.get_name_text(),
                _ => None,
            })
            .unwrap_or_default()
    }

    pub(crate) fn provider_environment(&self, provider: &str, type_name: &str) -> LuaType {
        self.provider_environment_at(provider, type_name, None)
    }

    fn provider_environment_at(
        &self,
        provider: &str,
        type_name: &str,
        offset: Option<TextSize>,
    ) -> LuaType {
        let Some(selection) = self.db().environment_providers.get(provider) else {
            return LuaType::Unknown;
        };
        let mut types = Vec::with_capacity(selection.releases.len());
        let guard = if selection.releases.len() > 1 {
            offset
                .zip(selection.guard.as_ref())
                .map(|(offset, guard)| self.version_constraints_at(offset, guard))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for release in &selection.releases {
            if guard
                .iter()
                .any(|(minimum, accepts)| (&release.version >= minimum) != *accepts)
            {
                continue;
            }
            let Some(definition) = crate::file_path_to_uri(&release.entry)
                .and_then(|uri| self.db().lookup_file_id(&uri))
                .and_then(|file| self.resolve_type_def_in(file, type_name))
            else {
                return LuaType::Unknown;
            };
            types.push(self.type_def_ref(&definition));
        }
        if types.is_empty() {
            LuaType::Unknown
        } else {
            LuaType::from_vec(types)
        }
    }

    fn version_constraints_at(
        &self,
        offset: TextSize,
        guard: &VersionGuard,
    ) -> Vec<(Version, bool)> {
        let Some(token) = self
            .syntax_tree()
            .and_then(|tree| tree.get_red_root().token_at_offset(offset).right_biased())
        else {
            return Vec::new();
        };
        let mut constraints = Vec::new();
        for branch in token.parent_ancestors().filter_map(LuaIfStat::cast) {
            if branch
                .get_block()
                .is_some_and(|block| block.get_range().contains(offset))
            {
                if let Some(minimum) = branch
                    .get_condition_expr()
                    .and_then(|expr| self.version_guard_minimum(&expr, guard))
                {
                    constraints.push((minimum, true));
                }
                continue;
            }
            let in_clause = branch
                .get_all_clause()
                .any(|clause| clause.get_range().contains(offset));
            if !in_clause {
                continue;
            }
            if let Some(minimum) = branch
                .get_condition_expr()
                .and_then(|expr| self.version_guard_minimum(&expr, guard))
            {
                constraints.push((minimum, false));
            }
            for clause in branch.get_all_clause() {
                if let LuaIfClauseStat::ElseIf(clause) = clause {
                    if clause.get_range().contains(offset) {
                        if clause
                            .get_block()
                            .is_some_and(|block| block.get_range().contains(offset))
                            && let Some(minimum) = clause
                                .get_condition_expr()
                                .and_then(|expr| self.version_guard_minimum(&expr, guard))
                        {
                            constraints.push((minimum, true));
                        }
                        break;
                    }
                    if let Some(minimum) = clause
                        .get_condition_expr()
                        .and_then(|expr| self.version_guard_minimum(&expr, guard))
                    {
                        constraints.push((minimum, false));
                    }
                }
            }
        }
        constraints
    }

    fn version_guard_minimum(&self, expr: &LuaExpr, guard: &VersionGuard) -> Option<Version> {
        let call = if guard.returns_one {
            let LuaExpr::BinaryExpr(binary) = expr else {
                return None;
            };
            if binary.get_op_token()?.get_op() != BinaryOperator::OpEq {
                return None;
            }
            let (left, right) = binary.get_exprs()?;
            match (&left, &right) {
                (LuaExpr::CallExpr(call), LuaExpr::LiteralExpr(value))
                | (LuaExpr::LiteralExpr(value), LuaExpr::CallExpr(call))
                    if value.get_text() == "1" =>
                {
                    call.clone()
                }
                _ => return None,
            }
        } else if let LuaExpr::CallExpr(call) = expr {
            call.clone()
        } else {
            return None;
        };
        let prefix = call.get_prefix_expr()?;
        if prefix.get_text() != guard.function
            || self
                .lexical_environment_name(guard.function.split('.').next()?, prefix.get_position())
        {
            return None;
        }
        let LuaExpr::LiteralExpr(literal) = call.get_args_list()?.get_args().next()? else {
            return None;
        };
        let LuaLiteralToken::String(version) = literal.get_literal()? else {
            return None;
        };
        let value = version.get_value();
        let version = value.strip_prefix(&guard.version_prefix)?;
        Version::parse(version)
            .or_else(|_| Version::parse(&format!("{version}.0")))
            .ok()
    }

    fn annotated_environment_at(&self, spec: &EnvironmentSpec, offset: TextSize) -> LuaType {
        if let Some(provider) = &spec.provider {
            self.provider_environment_at(
                provider,
                &self.doc_environment_name(spec.ty),
                Some(offset),
            )
        } else {
            let name = self.doc_environment_name(spec.ty);
            if !name.is_empty()
                && let Some(provider) = self.db().active_environment_provider(self.file_id())
                && self
                    .db()
                    .environment_providers
                    .get(provider)
                    .is_some_and(|selection| selection.releases.len() > 1)
                && !self.provider_environment(provider, &name).is_unknown()
            {
                return self.provider_environment_at(provider, &name, Some(offset));
            }
            self.project_environment(spec)
        }
    }

    pub(crate) fn configured_environment(&self) -> Option<&EmmyrcFolderEnvironment> {
        let config = self.db().config()?;
        let path = self.file_path()?;
        config.workspace.environments.for_file(&path)
    }

    /// The table used for bare-name lookup. An unknown table still supersedes globals.
    pub fn environment_at(&self, offset: TextSize) -> Option<LuaType> {
        let facts = self.file_facts()?;
        if facts.lexical_environment
            && let Some(decl) = facts.find_visible_decl_before_offset("_ENV", offset)
            && !matches!(decl.kind, DeclKind::Global)
        {
            return Some(self.type_of_decl_at(&decl.id, offset));
        }
        let infer_callbacks = !self.db().callback_environment_files.is_empty();
        if (!facts.closure_environments.is_empty() || infer_callbacks)
            && let Some(token) = self
                .syntax_tree()?
                .get_red_root()
                .token_at_offset(offset)
                .right_biased()
        {
            for closure in token.parent_ancestors().filter_map(LuaClosureExpr::cast) {
                if let Some(spec) = facts.closure_environments.get(&closure.get_syntax_id()) {
                    return Some(self.annotated_environment_at(spec, offset));
                }
                if infer_callbacks
                    && let Some(environment) = self.contextual_callback_environment(&closure)
                {
                    return Some(environment);
                }
            }
        }
        if let Some(spec) = &facts.chunk_environment {
            return Some(self.annotated_environment_at(spec, offset));
        }
        match self.configured_environment()? {
            EmmyrcFolderEnvironment::Type(ty) => Some(self.type_from_name(ty)),
            EmmyrcFolderEnvironment::Provider {
                provider,
                type_name,
            } => Some(self.provider_environment_at(provider, type_name, Some(offset))),
        }
    }

    fn contextual_callback_environment(&self, closure: &LuaClosureExpr) -> Option<LuaType> {
        let args = closure.get_parent::<LuaCallArgList>()?;
        let call = args.get_parent::<LuaCallExpr>()?;
        let index = args
            .get_args()
            .position(|arg| arg.get_syntax_id() == closure.get_syntax_id())?;
        let key = (self.file_id(), closure.get_syntax_id());
        if let Some(cached) = self.cache.borrow().callback_environments.get(&key) {
            return cached.clone();
        }
        if !self
            .cache
            .borrow_mut()
            .callback_environment_in_progress
            .insert(key)
        {
            return None;
        }
        let environments = self.callback_environments(&call, index);
        let environment = (!environments.is_empty()).then(|| LuaType::from_vec(environments));
        let mut cache = self.cache.borrow_mut();
        cache.callback_environment_in_progress.remove(&key);
        cache.callback_environments.insert(key, environment.clone());
        environment
    }

    /// A bare write in an inferred callback may have been indexed as a global before
    /// its cross-file signature was available. Exclude it at semantic lookup sites.
    pub fn is_environment_scoped_decl(&self, id: &crate::SemanticId) -> bool {
        if self.db().callback_environment_files.is_empty() {
            return false;
        }
        if let Some(result) = self
            .cache
            .borrow()
            .environment_scoped_decls
            .get(id)
            .copied()
        {
            return result;
        }
        let crate::SemanticId::Decl(key) = id else {
            return false;
        };
        let source = self.model_for(key.file_id);
        if !source
            .file_facts()
            .and_then(|facts| facts.decl_by_id(id))
            .is_some_and(|decl| matches!(decl.kind, DeclKind::Global))
        {
            return false;
        }
        // Resolving the callback's API can itself look up globals.
        self.cache
            .borrow_mut()
            .environment_scoped_decls
            .insert(id.clone(), false);
        let result = source.environment_at(key.name_range.start()).is_some();
        self.cache
            .borrow_mut()
            .environment_scoped_decls
            .insert(id.clone(), result);
        result
    }

    pub(crate) fn callback_environments(&self, call: &LuaCallExpr, index: usize) -> Vec<LuaType> {
        let Some(prefix) = call.get_prefix_expr() else {
            return Vec::new();
        };
        let Some(args) = call.get_args_list() else {
            return Vec::new();
        };
        let mut environments = Vec::new();
        let mut has_plain_callback = false;
        for candidate in self.callable_candidates_for_expr(&prefix) {
            let colon_call = call.is_colon_call();
            let explicit_self = candidate
                .get_params()
                .first()
                .is_some_and(|(name, _)| name == "self");
            let implicit_self = candidate.is_colon_define() && !explicit_self;
            let param_start = usize::from(colon_call && !implicit_self);
            let arg_start = usize::from(!colon_call && implicit_self);
            let Some(index_in_params) = index
                .checked_sub(arg_start)
                .map(|index| index + param_start)
            else {
                continue;
            };
            let Some((_, Some(expected))) = candidate.get_params().get(index_in_params) else {
                continue;
            };
            let callbacks = self.callable_functions_cached(expected);
            if callbacks.is_empty() {
                continue;
            }
            let matches_other_args = args.get_args().enumerate().all(|(arg_index, arg)| {
                if arg_index == index || matches!(arg, LuaExpr::ClosureExpr(_)) {
                    return true;
                }
                let Some(param_index) = arg_index.checked_sub(arg_start).map(|i| i + param_start)
                else {
                    return true;
                };
                let Some((_, Some(expected))) = candidate.get_params().get(param_index) else {
                    return true;
                };
                let actual = self.type_of_expr(arg.get_syntax_id());
                if let LuaType::Union(union) = &actual {
                    union
                        .iter()
                        .any(|arm| self.type_check_cached(arm, expected, false) != Some(false))
                } else {
                    self.type_check_cached(&actual, expected, false) != Some(false)
                }
            });
            if matches_other_args {
                for callback in callbacks {
                    if let Some(environment) = callback.environment() {
                        if !environments.contains(environment) {
                            environments.push(environment.clone());
                        }
                    } else {
                        has_plain_callback = true;
                    }
                }
            }
        }
        if has_plain_callback && !environments.is_empty() {
            environments.push(LuaType::Global);
        }
        environments
    }

    /// Public members of the active environment, used for bare-name completion.
    pub fn environment_members(&self, environment: &LuaType) -> Vec<MemberInfo> {
        let ty = expand_alias_generic(self, environment);
        if let LuaType::Union(union) = &ty {
            let mut arms = union.into_vec().into_iter();
            let Some(first) = arms.next() else {
                return Vec::new();
            };
            let mut members = self.environment_members(&first);
            for arm in arms {
                let next = self.environment_members(&arm);
                members.retain_mut(|existing| {
                    let Some(other) = next.iter().find(|member| member.key == existing.key) else {
                        return false;
                    };
                    existing.typ = LuaType::from_vec(vec![existing.typ.clone(), other.typ.clone()]);
                    if existing.id != other.id {
                        existing.id = None;
                        existing.file_id = None;
                    }
                    true
                });
            }
            return members;
        }
        self.member_infos(&ty)
            .into_iter()
            .filter(|member| {
                member.id.as_ref().is_none_or(|id| {
                    member
                        .file_id
                        .and_then(|file| self.file_facts_of(file))
                        .and_then(|facts| facts.member_by_id(id))
                        .is_some_and(|member| member.visibility == VisibilityKind::Public)
                })
            })
            .collect()
    }

    pub(crate) fn environment_member(
        &self,
        environment: &LuaType,
        name: &str,
    ) -> Option<MemberInfo> {
        if let Some(member) = self
            .environment_members(environment)
            .into_iter()
            .find(|member| member.key.get_name() == Some(name))
        {
            return Some(member);
        }
        if !self.environment_inherits_globals(environment, &mut Vec::new()) {
            return None;
        }
        let id = self.global_decl(name)?;
        Some(MemberInfo {
            key: crate::LuaMemberKey::Name(name.into()),
            typ: self.type_of_decl(&id).unwrap_or(LuaType::Unknown),
            file_id: None,
            id: Some(id),
            is_method: false,
        })
    }

    pub fn environment_has_global_fallback(&self, ty: &LuaType) -> bool {
        self.environment_inherits_globals(ty, &mut Vec::new())
    }

    fn environment_inherits_globals(
        &self,
        ty: &LuaType,
        seen: &mut Vec<crate::LuaTypeDeclId>,
    ) -> bool {
        match ty {
            LuaType::Global => true,
            LuaType::Ref(id) | LuaType::Def(id) if !seen.contains(id) => {
                seen.push(id.clone());
                let result = self
                    .base_types(id)
                    .iter()
                    .any(|base| self.environment_inherits_globals(base, seen));
                seen.pop();
                result
            }
            LuaType::Union(union) => union
                .iter()
                .all(|arm| self.environment_inherits_globals(arm, seen)),
            _ => false,
        }
    }

    pub(crate) fn explicitly_rebound_environment(
        &self,
        call: &LuaCallExpr,
        callee: &LuaExpr,
    ) -> Option<(LuaExpr, LuaType)> {
        if self.file_facts()?.lexical_environment {
            return None;
        }
        if let LuaExpr::CallExpr(rebind) = callee {
            return self.setfenv_arguments(rebind);
        }
        // Adjacent straight-line statements preserve the function binding between
        // installing the environment and calling it.
        let LuaExpr::NameExpr(name) = callee else {
            return None;
        };
        let statement = call.get_parent::<emmylua_parser::LuaCallExprStat>()?;
        let previous = statement
            .syntax()
            .prev_sibling()
            .and_then(emmylua_parser::LuaCallExprStat::cast)?
            .get_call_expr()?;
        let (function, environment) = self.setfenv_arguments(&previous)?;
        let LuaExpr::NameExpr(installed) = &function else {
            return None;
        };
        let owner = self.resolve_local_name(name.get_position())?;
        (self.resolve_local_name(installed.get_position()).as_ref() == Some(&owner))
            .then_some((function, environment))
    }

    fn setfenv_arguments(&self, call: &LuaCallExpr) -> Option<(LuaExpr, LuaType)> {
        let prefix = call.get_prefix_expr()?;
        let LuaExpr::NameExpr(name) = &prefix else {
            return None;
        };
        if name.get_name_text().as_deref() != Some("setfenv") {
            return None;
        }
        self.resolves_to_builtin(prefix, "setfenv")?;
        let args = call.get_args_list()?;
        let mut args = args.get_args();
        let function = args.next()?;
        let environment = args.next()?;
        match &environment {
            LuaExpr::NameExpr(name) if self.resolve_local_name(name.get_position()).is_some() => {}
            LuaExpr::TableExpr(table) if table.get_fields().next().is_none() => {}
            _ => return None,
        }
        Some((function, self.type_of_expr(environment.get_syntax_id())))
    }

    pub(crate) fn known_environment_mismatch(
        &self,
        provided: &LuaType,
        required: &LuaType,
    ) -> bool {
        if provided.is_unknown()
            || provided.is_any()
            || required.is_unknown()
            || required.is_any()
            || provided == required
        {
            return false;
        }
        if let LuaType::Union(arms) = provided {
            return arms
                .iter()
                .any(|arm| self.known_environment_mismatch(arm, required));
        }
        if matches!(provided, LuaType::Ref(id) | LuaType::Def(id) if self.type_def_of(id).is_none())
        {
            return false;
        }
        self.environment_members(required).iter().any(|member| {
            let Some(name) = member.key.get_name() else {
                return false;
            };
            match self.environment_member(provided, name) {
                Some(supplied) => {
                    self.type_check_cached(&supplied.typ, &member.typ, false) == Some(false)
                }
                None => !member.typ.is_nullable(),
            }
        })
    }

    pub(crate) fn lexical_environment_name(&self, name: &str, offset: TextSize) -> bool {
        self.file_facts()
            .and_then(|facts| facts.find_visible_decl_before_offset(name, offset))
            .is_some_and(|decl| !matches!(decl.kind, DeclKind::Global))
    }
}

#[cfg(test)]
mod tests {
    use crate::{DiagnosticCode, SemanticId, test_lib::VirtualWorkspace};

    #[test]
    fn chunk_environment_resolves_fields_without_exporting_writes() {
        let mut ws = VirtualWorkspace::new();
        let file = ws.def(
            r#"
---@env (chunk) BuildEnv
---@class BuildEnv
---@field retries integer
---@field target fun(name: string)
---@field private token string

target("docs")
retries = 3
local function nested()
    target("nested")
end
"#,
        );
        let model = ws.analysis.semantic_model(file);
        let target = model
            .name_uses()
            .unwrap()
            .iter()
            .find(|use_| use_.name == "target")
            .unwrap();
        assert!(matches!(
            model.resolve_name(target.syntax.get_range().start()),
            Some(SemanticId::Member(_))
        ));
        assert!(model.global_decl("retries").is_none());
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) BuildEnv
token = "secret"
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::AssignTypeMismatch,
            r#"
---@env (chunk) BuildEnv
retries = "wrong"
"#
        ));
    }

    #[test]
    fn callback_environment_follows_the_callable_alias() {
        let mut ws = VirtualWorkspace::new();
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@class BuildEnv
---@field target fun(name: string)

---@param cb fun()
---@paramenv cb BuildEnv
local function register(cb) end
local alias = register

alias(function()
    target("docs")
end)
"#
        ));
    }

    #[test]
    fn callback_environment_follows_the_selected_overload() {
        let mut ws = VirtualWorkspace::new();
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@class BuildEnv
---@field target fun(name: string)

---@class CleanupEnv
---@field remove fun(name: string)

---@overload fun(mode: "build", cb: fun() [env(BuildEnv)])
---@overload fun(mode: "cleanup", cb: fun() [env(CleanupEnv)])
local function run(mode, cb) end

run("build", function()
    target("docs")
end)
run("cleanup", function()
    remove("docs")
end)
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@overload fun(mode: "build", cb: fun() [env(BuildEnv)])
---@overload fun(mode: "cleanup", cb: fun() [env(CleanupEnv)])
local function run(mode, cb) end
---@type "build" | "cleanup"
local mode
run(mode, function()
    target("docs")
end)
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@overload fun(mode: "build", cb: fun() [env(BuildEnv)])
---@overload fun(mode: "plain", cb: fun())
local function run(mode, cb) end

---@type "build" | "plain"
local mode
run(mode, function()
    target("docs")
end)
"#,
        ));
    }
    #[test]
    fn busted_provider_only_applies_in_opted_in_chunks() {
        let config: crate::Emmyrc = serde_json::from_value(serde_json::json!({
            "workspace": { "environments": {
                "providers": {
                    "busted": { "source": "builtin:busted", "version": ">=2.3.0 <2.3.1" }
                }
            } }
        }))
        .unwrap();
        let mut ws = VirtualWorkspace::new_with_config(config);
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) provider("busted", BustedEnv)

describe("suite", function()
    it("test", function()
        assert.same(1, math.abs(-1))
    end)
end)
"#
        ));
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::ParamTypeMismatch,
            r#"
---@env (chunk) provider("busted", BustedEnv)

describe("suite", function() end)
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"describe("suite", function() end)"#
        ));
    }

    #[test]
    fn lexical_lua_52_environment_shadows_a_chunk_environment() {
        let mut ws = VirtualWorkspace::new();
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) { target: fun() }

target()
do
    local _ENV = { remove = function() end }
    remove()
end
target()
"#
        ));
    }
    #[test]
    fn range_guard_and_provider_selectors_keep_release_types_distinct() {
        use crate::resources::environment::{SelectedProvider, SelectedRelease, VersionGuard};
        use semver::Version;

        let mut ws = VirtualWorkspace::new_with_init_std_lib();
        let base = ws.virtual_url_generator.base.clone();
        let older = base.join("old");
        let newer = base.join("new");
        for folder in [&older, &newer] {
            ws.analysis
                .add_library_workspace(&crate::WorkspaceFolder::new(folder.clone(), true));
        }
        let old_entry = older.join("environment.lua");
        let new_entry = newer.join("environment.lua");
        let release = |minor, entry| SelectedRelease {
            version: Version::new(0, minor, 0),
            entry,
        };
        ws.analysis.db.environment_providers.insert(
            "range".to_owned(),
            SelectedProvider {
                releases: vec![
                    release(10, old_entry.clone()),
                    release(11, new_entry.clone()),
                ],
                guard: Some(VersionGuard {
                    function: "host.has".to_owned(),
                    version_prefix: "host-".to_owned(),
                    returns_one: true,
                }),
            },
        );
        ws.analysis.db.environment_providers.insert(
            "old".to_owned(),
            SelectedProvider {
                releases: vec![release(10, old_entry.clone())],
                guard: None,
            },
        );
        ws.analysis.db.environment_providers.insert(
            "new".to_owned(),
            SelectedProvider {
                releases: vec![release(11, new_entry.clone())],
                guard: None,
            },
        );
        ws.analysis.update_files_by_path(vec![
            (
                old_entry,
                Some(
                    r#"
---@meta _
---@class (internal) HostEnv : global
---@field host { has: fun(version: string): integer }
---@field old_only fun()
"#
                    .to_owned(),
                ),
            ),
            (
                new_entry,
                Some(
                    r#"
---@meta _
---@class (internal) HostEnv : global
---@field host { has: fun(version: string): integer }
---@field new_only fun()
"#
                    .to_owned(),
                ),
            ),
            (
                older.join("provider_api.lua"),
                Some(
                    r#"
---@meta provider_api
---@class (internal) ProviderAPI
---@field stable string
local M = {}
return M
"#
                    .to_owned(),
                ),
            ),
            (
                newer.join("provider_api.lua"),
                Some(
                    r#"
---@meta provider_api
---@class (internal) ProviderAPI
---@field stable string
---@field new_only string
local M = {}
return M
"#
                    .to_owned(),
                ),
            ),
        ]);
        assert!(ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) provider("range", HostEnv)

if host.has("host-0.11") == 1 then
    new_only()
else
    old_only()
end
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) provider("range", HostEnv)
new_only()
"#
        ));
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            r#"
---@env (chunk) provider("old", HostEnv)
new_only()
"#
        ));

        let ranged = ws.def(r#"---@env (chunk) provider("range", HostEnv)"#);
        let model = ws.analysis.semantic_model(ranged);
        let variant = model.type_from_name("ProviderAPI");
        let module = model.require_module_type("provider_api");
        for ty in [&variant, &module] {
            assert!(model.environment_member(ty, "stable").is_some(), "{ty:?}");
            assert!(model.environment_member(ty, "new_only").is_none());
        }

        ws.def_file(
            "legacy.lua",
            r#"
---@env (chunk) provider("old", HostEnv)

---@return HostEnv
local function legacy() end
return legacy
"#,
        );
        let modern = ws.def_file(
            "modern.lua",
            r#"
---@env (chunk) provider("new", HostEnv)
local legacy = require("legacy")
local result = legacy()
"#,
        );
        let model = ws.analysis.semantic_model(modern);
        use emmylua_parser::{LuaAstNode, LuaCallExpr};
        let call = model
            .syntax_tree()
            .unwrap()
            .get_red_root()
            .descendants()
            .filter_map(LuaCallExpr::cast)
            .find(|call| call.get_prefix_expr().unwrap().get_text() == "legacy")
            .unwrap();
        let result = model.type_of_expr(call.get_syntax_id());
        assert!(
            model.environment_member(&result, "old_only").is_some(),
            "{result:?}"
        );
        assert!(model.environment_member(&result, "new_only").is_none());
    }

    #[test]
    fn named_callback_checks_environment_compatibility() {
        let mut ws = VirtualWorkspace::new();
        ws.def(
            r#"
---@class BuildEnv
---@field target fun(name: string)
---@class CleanupEnv
---@field remove fun(name: string)
"#,
        );
        let code = |environment| {
            format!(
                r#"
---@env BuildEnv
local function build()
    target("docs")
end

---@param cb fun()
---@paramenv cb {environment}
local function register(cb) end
register(build)
"#
            )
        };
        assert!(ws.has_no_diagnostic(DiagnosticCode::ParamTypeMismatch, &code("BuildEnv")));
        assert!(!ws.has_no_diagnostic(DiagnosticCode::ParamTypeMismatch, &code("CleanupEnv")));
    }

    #[test]
    fn writes_in_contextual_callbacks_remain_scoped() {
        let mut ws = VirtualWorkspace::new();
        ws.def(
            r#"
---@class BuildEnv

---@param cb fun()
---@paramenv cb BuildEnv
local function run(cb) end
run(function()
    invented_global = 42
end)
"#,
        );
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::UndefinedGlobal,
            "local value = invented_global"
        ));
    }
    #[test]
    fn setfenv_reports_a_known_incompatible_rebinding() {
        let mut rc = crate::Emmyrc::default();
        rc.runtime.version = crate::EmmyrcLuaVersion::Lua51;
        let mut ws = VirtualWorkspace::new_with_config(rc);
        assert!(!ws.has_no_diagnostic(
            DiagnosticCode::ParamTypeMismatch,
            r#"
---@env { target: fun() }
local function f() target() end
local cleanup = {}
setfenv(f, cleanup)
f()
"#
        ));
    }
}
