//! Isolated QuickJS-NG interpreters for user-authored TypeScript presentations.
use crate::{
    icons::generate_procedural_icon_png, ts_strip::strip_typescript,
    wasm_compute::WasmComputeInstance,
};
use rquickjs::{Context, Function, Module, Runtime};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use vapor_proto::{
    NameTaskOutput, SlotAdviceMode, StackAxis, ViewNode, WorkspacePage, valid_workspace_page_id,
};

/// Default instruction-fuel cap per UI slot evaluation (`<= 50 ms`).
pub const DEFAULT_SLOT_FUEL: u64 = 40_000;
/// Default wall-clock deadline per UI slot evaluation (`50 ms`).
pub const DEFAULT_SLOT_TIMEOUT: Duration = Duration::from_millis(50);
/// Default heap memory cap per isolate (`64 MB`).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Execution budget enforced on every TypeScript plugin invocation.
#[derive(Debug, Clone, Copy)]
pub struct TsSandboxLimits {
    pub max_fuel: u64,
    pub timeout: Duration,
    pub max_memory_bytes: usize,
}

impl Default for TsSandboxLimits {
    fn default() -> Self {
        Self {
            max_fuel: DEFAULT_SLOT_FUEL,
            timeout: DEFAULT_SLOT_TIMEOUT,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
        }
    }
}

/// Composes a plugin's `lens_node` with the host's `default_node` according to [`SlotAdviceMode`].
#[must_use]
pub fn compose_slot_advice(
    mode: SlotAdviceMode,
    lens_node: ViewNode,
    default_node: ViewNode,
) -> ViewNode {
    if !crate::presentation_limits::composition_fits(mode, &lens_node, &default_node) {
        return default_node;
    }
    match mode {
        SlotAdviceMode::Replace => lens_node,
        SlotAdviceMode::Before => ViewNode::Stack {
            axis: StackAxis::Horizontal,
            gap_pt: 6,
            children: vec![lens_node, default_node],
        },
        SlotAdviceMode::After => ViewNode::Stack {
            axis: StackAxis::Horizontal,
            gap_pt: 6,
            children: vec![default_node, lens_node],
        },
        SlotAdviceMode::Around => {
            let mut substituted = false;
            let out = substitute_default_slot(lens_node, &default_node, &mut substituted);
            if substituted {
                out
            } else {
                ViewNode::Stack {
                    axis: StackAxis::Horizontal,
                    gap_pt: 6,
                    children: vec![out, default_node],
                }
            }
        }
    }
}

fn substitute_default_slot(
    node: ViewNode,
    default_node: &ViewNode,
    substituted: &mut bool,
) -> ViewNode {
    match node {
        ViewNode::DefaultSlot => {
            *substituted = true;
            default_node.clone()
        }
        ViewNode::IconTile {
            icon_sha256,
            fallback_glyph,
            accent_hex,
            size_pt,
            child,
        } => ViewNode::IconTile {
            icon_sha256,
            fallback_glyph,
            accent_hex,
            size_pt,
            child: child.map(|c| Box::new(substitute_default_slot(*c, default_node, substituted))),
        },
        ViewNode::Stack {
            axis,
            gap_pt,
            children,
        } => ViewNode::Stack {
            axis,
            gap_pt,
            children: children
                .into_iter()
                .map(|c| substitute_default_slot(c, default_node, substituted))
                .collect(),
        },
        other => other,
    }
}

type PageLabels = Vec<(String, String)>;

#[derive(Debug)]
struct Plugin {
    id: String,
    js: String,
    slots: Vec<String>,
    pages: PageLabels,
    limits: TsSandboxLimits,
    permissions: Option<vapor_proto::PluginPermissions>,
}

impl Plugin {
    fn permits(&self, slot: &str) -> bool {
        self.permissions
            .as_ref()
            .is_none_or(|p| p.ui_slots.iter().any(|s| s == "*" || s == slot))
    }
    /// Bind isolated documents to the reviewed package, even inside nested advice.
    fn prepare_view(&self, node: &mut ViewNode, remaining: &mut usize, depth: usize) -> bool {
        if depth > 24 || *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        match node {
            ViewNode::IsolatedWebSurface {
                plugin_id,
                title,
                html,
                height_pt,
            } => {
                if self.permissions.as_ref().is_none_or(|permissions| {
                    !permissions
                        .ui_slots
                        .iter()
                        .any(|scope| scope == "web.surface")
                }) || title.is_empty()
                    || title.len() > 160
                    || html.len() > 32 * 1024
                    || !(64..=600).contains(height_pt)
                {
                    return false;
                }
                plugin_id.clone_from(&self.id);
                true
            }
            ViewNode::Stack { children, .. } => children
                .iter_mut()
                .all(|child| self.prepare_view(child, remaining, depth + 1)),
            ViewNode::IconTile {
                child: Some(child), ..
            } => self.prepare_view(child, remaining, depth + 1),
            ViewNode::Canvas2D {
                width,
                height,
                commands,
            } => {
                (1..=1024).contains(width) && (1..=1024).contains(height) && commands.len() <= 2048
            }
            _ => true,
        }
    }

    fn input<'a>(&self, raw: &'a Value) -> std::borrow::Cow<'a, Value> {
        let Some(scopes) = &self.permissions else {
            return std::borrow::Cow::Borrowed(raw);
        };
        fn filter(value: &mut Value, allowed: &[String]) {
            match value {
                Value::Object(object) => {
                    if let Some(facets) = object.get_mut("facets").and_then(Value::as_object_mut) {
                        facets.retain(|name, _| {
                            allowed.iter().any(|scope| scope == "*" || scope == name)
                        });
                    }
                    for value in object.values_mut() {
                        filter(value, allowed);
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        filter(item, allowed);
                    }
                }
                _ => {}
            }
        }
        let mut input = raw.clone();
        filter(&mut input, &scopes.facets_read);
        std::borrow::Cow::Owned(input)
    }
}

#[derive(Default, Debug)]
pub struct TsPluginEngine {
    plugins: Vec<Plugin>,
    limits: TsSandboxLimits,
}

const HOST_JS: &str = r#"
globalThis.definePlugin = descriptor => descriptor;
globalThis.Vapor = Object.freeze({iconMeta: seed => JSON.parse(__iconMeta(String(seed)))});
globalThis.WebAssembly = Object.freeze({instantiate(bytes) {
    const id=__wasmLoad(Array.from(bytes));
    return {instance:{exports:new Proxy(Object.create(null), {
        get: (_,name) => (...args) => __wasmCall(id,String(name),args)
    })}};
}});
"#;

fn run(
    limits: TsSandboxLimits,
    plugin: Option<&str>,
    expression: &str,
    arg: &Value,
    key: &str,
) -> Result<Value, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(limits.max_memory_bytes.min(DEFAULT_MAX_MEMORY_BYTES));
    rt.set_max_stack_size(256 * 1024);
    let until = Instant::now() + limits.timeout.min(DEFAULT_SLOT_TIMEOUT);
    let mut interrupts = limits.max_fuel.div_ceil(10_000).max(1);
    let exhausted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hit = exhausted.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        interrupts = interrupts.saturating_sub(1);
        let stop = interrupts == 0 || Instant::now() >= until;
        if stop {
            hit.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        stop
    })));
    let ctx = Context::full(&rt).map_err(|_| "QuickJS memory limit exceeded".to_owned())?;
    let result = ctx.with(|ctx| -> rquickjs::Result<String> {
        let globals=ctx.globals();
        let failures=|msg: String|rquickjs::Exception::throw_message(&ctx,&msg);
        globals.set("__arg",ctx.json_parse(arg.to_string())?)?;
        globals.set("__key",key)?;
        globals.set("__iconMeta", Function::new(ctx.clone(),|ctx_err:rquickjs::Ctx,seed:String| {
            if seed.len()>4096 {return Err(rquickjs::Exception::throw_message(&ctx_err,"icon seed too long"))}
            generate_procedural_icon_png(&seed,None,128).map(|i|json!({"icon_sha256":i.sha256,"fallback_glyph":i.fallback_glyph,"accent_hex":i.accent_hex}).to_string()).map_err(|e|rquickjs::Exception::throw_message(&ctx_err,&e))
        })?)?;
        let kernels=std::rc::Rc::new(std::cell::RefCell::new(Vec::<WasmComputeInstance>::new()));
        let loads=kernels.clone();
        globals.set("__wasmLoad",Function::new(ctx.clone(),move |err_ctx:rquickjs::Ctx,bytes:Vec<u8>| {
            let mut kernels=loads.borrow_mut();
            if kernels.len()>=2 {return Err(rquickjs::Exception::throw_message(&err_ctx,"WASM instance limit"))}
            let kernel=WasmComputeInstance::instantiate(&bytes).map_err(|e|rquickjs::Exception::throw_message(&err_ctx,&e))?;
            kernels.push(kernel);
            Ok(kernels.len()-1)
        })?)?;
        globals.set("__wasmCall",Function::new(ctx.clone(),move |err_ctx:rquickjs::Ctx,id:usize,name:String,args:Vec<i32>| {
            kernels.borrow_mut().get_mut(id).ok_or_else(||rquickjs::Exception::throw_message(&err_ctx,"unknown WASM instance"))?.call(&name,&args).map_err(|e|rquickjs::Exception::throw_message(&err_ctx,&e))
        })?)?;
        ctx.eval::<(),_>(HOST_JS)?;
        if let Some(src)=plugin {
            let module=Module::declare(ctx.clone(),"plugin",src)?;
            let (module,promise)=module.eval()?;
            promise.finish::<()>()?;
            let desc: rquickjs::Object=module.get("default")?;
            globals.set("__plugin",desc)?;
        }
        let value:rquickjs::Value=ctx.eval(expression)?;
        let raw=ctx.json_stringify(value)?.map(|s|s.to_string()).transpose()?.unwrap_or_else(||"null".into());
        if raw.len()>512*1024{return Err(failures("plugin result too large".into()))}
        Ok(raw)
    });
    result
        .map_err(|e| {
            if exhausted.load(std::sync::atomic::Ordering::Relaxed) {
                return "plugin fuel limit or deadline exceeded".into();
            }
            let reason = ctx.with(|ctx| {
                if e.is_exception() {
                    let exception = ctx.catch();
                    if let Some(err) = exception.as_exception() {
                        return err.message().unwrap_or_else(|| "script exception".into());
                    }
                }
                e.to_string()
            });
            if reason.to_ascii_lowercase().contains("out of memory") {
                "QuickJS memory limit exceeded".into()
            } else {
                format!("plugin evaluation failed: {reason}")
            }
        })
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
}

impl TsPluginEngine {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_limits(limits: TsSandboxLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
    pub fn plugin_ids(&self) -> Vec<String> {
        self.plugins.iter().map(|p| p.id.clone()).collect()
    }
    pub fn declared_slots(&self, id: &str) -> &[String] {
        self.plugins
            .iter()
            .find(|p| p.id == id)
            .map_or(&[], |p| p.slots.as_slice())
    }
    pub fn register_ts_plugin(&mut self, id: &str, src: &str) -> Result<(), String> {
        self.register_ts_plugin_with_limits(id, src, self.limits)
    }
    pub fn register_ts_plugin_with_limits(
        &mut self,
        id: &str,
        src: &str,
        limits: TsSandboxLimits,
    ) -> Result<(), String> {
        let js = strip_typescript(src)?;
        let descriptor = run(
            limits,
            Some(&js),
            r#"[__plugin.id,Object.keys(__plugin.slots ?? {}),
            Object.entries(__plugin.pages ?? {}).slice(0,64)
              .filter(([id,p]) => id.length <= 128 && typeof p?.render === 'function')
              .map(([id,p]) => [id,typeof p.title === 'string' ? p.title.slice(0,120) : id])
        ]"#,
            &Value::Null,
            "",
        )?;
        let (declared, slots, mut pages): (String, Vec<String>, PageLabels) =
            serde_json::from_value(descriptor).map_err(|e| e.to_string())?;
        pages.retain(|(id, _)| valid_workspace_page_id(id));
        for (page, title) in &mut pages {
            let trimmed = title.trim();
            *title = if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                page.clone()
            } else {
                trimmed.into()
            };
        }
        if declared != id
            && !vapor_store::personal_lens_parent(id).is_some_and(|(_, parent)| parent == declared)
        {
            return Err("plugin identity mismatch".into());
        }
        let p = Plugin {
            id: id.into(),
            js,
            slots,
            pages,
            limits,
            permissions: None,
        };
        if let Some(entry) = self.plugins.iter_mut().find(|p| p.id == id) {
            *entry = p
        } else {
            self.plugins.push(p)
        }
        Ok(())
    }
    /// Load executable code only when both the stored signature and local grant match.
    pub fn register_installed_plugin(
        &mut self,
        p: &vapor_store::RegisteredPluginRecord,
    ) -> Result<(), String> {
        if !p.enabled {
            self.plugins.retain(|entry| entry.id != p.plugin_id);
            if p.plugin_id == "@vapor/bonsai-namer" {
                self.register_ts_plugin(&p.plugin_id, crate::BONSAI_NAMER_TS)?;
            }
            if p.plugin_id == "@vapor/forum" {
                self.register_ts_plugin(&p.plugin_id, crate::FORUM_PLUGIN_TS)?;
            }
            return Ok(());
        }
        let source = p
            .source_ts
            .as_deref()
            .ok_or("missing installed plugin code")?;
        vapor_store::verify_package_publisher(&p.plugin_id, &p.signer_pubkey_hex)?;
        vapor_store::verify_plugin_bundle_ed25519(
            &p.signer_pubkey_hex,
            &p.signature_hex,
            &p.plugin_id,
            &p.version,
            source.as_bytes(),
            &p.permissions,
        )?;
        if vapor_store::diff_plugin_permissions(Some(&p.permissions), &p.approved_permissions)
            .requires_approval()
        {
            return Err("grant exceeds signed permissions".into());
        }
        self.register_ts_plugin(&p.plugin_id, source)?;
        let registered = self
            .plugins
            .iter_mut()
            .find(|entry| entry.id == p.plugin_id)
            .ok_or("missing installed plugin")?;
        registered.permissions = Some(p.approved_permissions.clone());
        Ok(())
    }

    pub fn eval_ts_to_json(src: &str, limits: TsSandboxLimits) -> Result<Value, String> {
        run(limits, None, &strip_typescript(src)?, &Value::Null, "")
    }
    pub fn evaluate_name_task(&self, arg: &Value) -> Result<Option<NameTaskOutput>, String> {
        for p in self.plugins.iter().rev().filter(|p| p.permits("name_task")) {
            let Ok(out) = run(
                p.limits,
                Some(&p.js),
                "__plugin.nameTask?.(__arg)",
                &p.input(arg),
                "",
            ) else {
                continue;
            };
            if out.is_null() {
                continue;
            }
            let mut result = if let Some(title) = out.as_str() {
                NameTaskOutput {
                    title: Some(title.to_owned()),
                    ..Default::default()
                }
            } else {
                serde_json::from_value(out).map_err(|e| e.to_string())?
            };
            if let Some(scopes) = &p.permissions {
                let permits_ml = |wanted: &str| scopes.ml.iter().any(|s| s == wanted || s == "*");
                result.use_local_title &= permits_ml("llm.local");
                result.use_local_icon &= permits_ml("image.icon")
                    && scopes
                        .facets_write
                        .iter()
                        .any(|s| s == "*" || s == "session-art");
                result.facets.retain(|key, _| {
                    scopes
                        .facets_write
                        .iter()
                        .any(|scope| scope == "*" || scope == key)
                });
            }
            result.title = result.title.as_deref().and_then(vapor_core::tidy_title);
            return Ok(Some(result));
        }
        Ok(None)
    }
    pub fn evaluate_slot(
        &self,
        id: &str,
        arg: &Value,
        mut node: ViewNode,
    ) -> Result<ViewNode, String> {
        // A locally approved personal fork replaces its built-in only for the slots it declares.
        let overridden = |plugin: &Plugin| {
            self.plugins.iter().any(|fork| {
                fork.permits(id)
                    && fork.slots.iter().any(|s| s == id)
                    && vapor_store::personal_lens_parent(&fork.id)
                        .is_some_and(|(_, parent)| parent == plugin.id)
            })
        };
        for p in self
            .plugins
            .iter()
            .filter(|p| p.permits(id) && p.slots.iter().any(|s| s == id) && !overridden(p))
        {
            let Ok(out) = run(
                p.limits,
                Some(&p.js),
                "(() => {const s=__plugin.slots?.[__key];return s ? [s.mode ?? 'around', s.render(__arg,{slotId:__key})] : null})()",
                &p.input(arg),
                id,
            ) else {
                continue;
            };
            if let Ok((mode, mut next)) = serde_json::from_value::<(SlotAdviceMode, ViewNode)>(out)
                && p.prepare_view(&mut next, &mut 256, 0)
            {
                node = compose_slot_advice(mode, next, node)
            }
        }
        Ok(node)
    }
    fn workspace_page_owners(&self) -> BTreeMap<&str, (&Plugin, &str)> {
        let mut pages = BTreeMap::new();
        for plugin in self
            .plugins
            .iter()
            .rev()
            .filter(|p| p.permits("workspace.pages"))
        {
            for (id, title) in &plugin.pages {
                // Only the trusted Forum package receives the private Forum snapshot. Reserve
                // capacity for it even when many ordinary workspace pages are installed.
                if id == "forum" {
                    let personal_forum = vapor_store::personal_lens_parent(&plugin.id)
                        .is_some_and(|(_, parent)| parent == "@vapor/forum")
                        && plugin.permissions.as_ref().is_some_and(|grants| {
                            grants.facets_read.iter().any(|name| name == "@vapor/forum")
                        });
                    if plugin.id != "@vapor/forum" && !personal_forum {
                        continue;
                    }
                } else if pages.len() >= 255 {
                    continue;
                }
                pages.entry(id.as_str()).or_insert((plugin, title.as_str()));
            }
        }
        pages
    }
    pub fn workspace_pages(&self) -> Vec<WorkspacePage> {
        self.workspace_page_owners()
            .into_iter()
            .map(|(id, (plugin, title))| WorkspacePage {
                id: id.into(),
                title: title.into(),
                plugin_id: plugin.id.clone(),
            })
            .collect()
    }
    pub fn evaluate_page(&self, id: &str, arg: &Value) -> Result<ViewNode, String> {
        let (plugin, _) = self
            .workspace_page_owners()
            .get(id)
            .copied()
            .ok_or_else(|| format!("unknown plugin page {id}"))?;
        let value = run(
            plugin.limits,
            Some(&plugin.js),
            "__plugin.pages?.[__key]?.render(__arg)",
            &plugin.input(arg),
            id,
        )?;
        let mut node = serde_json::from_value(value)
            .map_err(|e| format!("invalid page from {}: {e}", plugin.id))?;
        if !plugin.prepare_view(&mut node, &mut 256, 0) || !crate::presentation_limits::fits(&node)
        {
            return Err("Page exceeds its presentation limits or grants".into());
        }
        Ok(node)
    }
    pub fn evaluate_badge_count(&self, id: &str, arg: &Value) -> Result<u64, String> {
        let Some(p) = self
            .plugins
            .iter()
            .find(|p| p.id == id && p.permits("workspace.pages"))
        else {
            return Ok(0);
        };
        Ok(run(
            p.limits,
            Some(&p.js),
            "__plugin.badgeCount?.(__arg)",
            &p.input(arg),
            id,
        )?
        .as_u64()
        .unwrap_or(0))
    }
}

#[cfg(test)]
mod web_surface_tests {
    use super::*;
    use vapor_proto::PluginPermissions;

    #[test]
    fn web_pages_require_device_scope_and_bind_the_actual_plugin_identity() {
        let source = r#"export default definePlugin({id:'example/page',pages:{demo:{render(){return {
            kind:'stack',axis:'vertical',children:[{kind:'isolated_web_surface',plugin_id:'another/id',
            title:'Weather',html:'<p>Clear</p>',height_pt:160}]}}}}})"#;
        let mut engine = TsPluginEngine::new();
        engine.register_ts_plugin("example/page", source).unwrap();
        assert!(engine.evaluate_page("demo", &Value::Null).is_err());
        let mut grant = PluginPermissions {
            ui_slots: vec!["workspace.pages".into()],
            ..Default::default()
        };
        let store = vapor_store::VaporStore::open_in_memory("web-fixture").unwrap();
        let (key, publisher) = vapor_store::generate_ed25519_keypair().unwrap();
        let install = |version: &str, permissions: &PluginPermissions| {
            let id = "example/page";
            let signature =
                vapor_store::sign_plugin_bundle(&key, id, version, source.as_bytes(), permissions)
                    .unwrap();
            let package = vapor_store::SignedPackage {
                id: id.into(),
                version: version.into(),
                permissions: permissions.clone(),
                source: source.into(),
                signature,
            };
            let bytes = serde_json::to_vec(&package).unwrap();
            store
                .install_signed_package(&bytes, &publisher, true, 1)
                .unwrap()
                .0
        };
        engine
            .register_installed_plugin(&install("1.0.0", &grant))
            .unwrap();
        assert!(engine.evaluate_page("demo", &Value::Null).is_err());
        grant.ui_slots.push("web.surface".into());
        engine
            .register_installed_plugin(&install("1.1.0", &grant))
            .unwrap();
        let ViewNode::Stack { children, .. } = engine.evaluate_page("demo", &Value::Null).unwrap()
        else {
            panic!("expected page content")
        };
        assert!(
            matches!(&children[0], ViewNode::IsolatedWebSurface {plugin_id, ..} if plugin_id == "example/page")
        );
    }
}

#[cfg(test)]
mod page_directory_tests {
    use super::*;
    #[test]
    fn pages_render_only_from_the_advertised_owner() {
        let mut engine = TsPluginEngine::new();
        engine.register_ts_plugin("local/reports",r#"export default definePlugin({id:"local/reports",pages:{reports:{render(){return {kind:"default_slot"}}}}})"#).unwrap();
        let broken = r#"export default definePlugin({id:"local/broken",pages:{reports:{title:"My reports",render(){throw Error("page unavailable")}}}})"#;
        engine.register_ts_plugin("local/broken", broken).unwrap();
        assert_eq!(engine.workspace_pages()[0].plugin_id, "local/broken");
        assert!(engine.evaluate_page("reports", &json!({})).is_err());
        let overflow = r#"const pages={}; for(let i=0;i<64;i++){pages["page"+i]={render(){return {kind:"default_slot"}}}} pages.reports={render(){return {kind:"default_slot"}}}; export default definePlugin({id:"local/overflow",pages})"#;
        engine
            .register_ts_plugin("local/overflow", overflow)
            .unwrap();
        assert_eq!(
            engine
                .workspace_pages()
                .iter()
                .find(|p| p.id == "reports")
                .unwrap()
                .plugin_id,
            "local/broken"
        );
        assert!(engine.evaluate_page("reports", &json!({})).is_err());
    }

    #[test]
    fn discovers_granted_renderers_with_the_same_precedence_as_evaluation() {
        let mut engine = TsPluginEngine::new();
        engine
            .register_ts_plugin("@vapor/forum", crate::FORUM_PLUGIN_TS)
            .unwrap();
        let custom = r#"export default definePlugin({id:"local/amend", pages:{
            forum:{title:"Our forum",render(){return {kind:"text",text:"hello"}}},
            review:{title:" Review ",render(){return {kind:"text",text:"review"}}},
            "invalid id":{render(){}}, config:{title:"data"}
        }})"#;
        engine.register_ts_plugin("local/amend", custom).unwrap();
        let catalog = engine.workspace_pages();
        assert_eq!(
            catalog
                .iter()
                .map(|p| (p.id.as_str(), p.title.as_str(), p.plugin_id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("forum", "Forum", "@vapor/forum"),
                ("review", "Review", "local/amend")
            ]
        );
        engine.plugins.last_mut().unwrap().permissions = Some(Default::default());
        assert_eq!(
            engine.workspace_pages(),
            [WorkspacePage {
                id: "forum".into(),
                title: "Forum".into(),
                plugin_id: "@vapor/forum".into()
            }]
        );
    }
}

#[cfg(test)]
mod naming_grant_tests {
    use super::*;
    #[test]
    fn name_task_ml_and_facet_requests_require_local_grants() {
        let mut engine = TsPluginEngine::new();
        engine.register_ts_plugin("local/test", r#"export default definePlugin({id:"local/test", nameTask(){return {title:"Desk",use_local_title:true,use_local_icon:true,facets:{mine:3,other:7}}}})"#).unwrap();
        let mut grants = vapor_proto::PluginPermissions {
            ui_slots: vec!["name_task".into()],
            facets_write: vec!["mine".into()],
            ..Default::default()
        };
        engine.plugins[0].permissions = Some(grants.clone());
        let answer = engine.evaluate_name_task(&json!({})).unwrap().unwrap();
        assert!(!answer.use_local_title && !answer.use_local_icon);
        assert_eq!(answer.facets.keys().collect::<Vec<_>>(), ["mine"]);
        grants.ml = vec!["llm.local".into(), "image.icon".into()];
        engine.plugins[0].permissions = Some(grants.clone());
        let answer = engine.evaluate_name_task(&json!({})).unwrap().unwrap();
        assert!(answer.use_local_title && !answer.use_local_icon);
        grants.facets_write.push("session-art".into());
        engine.plugins[0].permissions = Some(grants);
        assert!(
            engine
                .evaluate_name_task(&json!({}))
                .unwrap()
                .unwrap()
                .use_local_icon
        );
    }
}
