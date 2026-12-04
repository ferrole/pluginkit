//! 插件装载：从目录 / 源码 / manifest 加载，卸载、启停与热重载。
//!
//! 装载/卸载在别的线程调用插件时同样成立：`unload` 先把登记项摘出插件表，
//! 再等执行锁——在途调用跑完才轮到 `plugin_shutdown`，之后排在锁上的
//! 调用看到的是「未启用」而不再执行脚本。

use std::collections::VecDeque;

use super::*;
use crate::manifest::PLUGIN_API_VERSION;

impl PluginHost {
    // ------------------------------------------------------------------
    // 加载
    // ------------------------------------------------------------------

    /// 从目录加载插件（读清单 `plugin.toml` / `plugin.kdl` + 入口产物）。
    /// 策略开启 `require_signed` 时先验 ed25519 签名（[`crate::sign`]）——
    /// 而且排在读目录里任何东西之前：验不过的目录，连它的 manifest 报错
    /// 都不该被信任。
    pub fn load_dir(&self, dir: &Path) -> Result<String, PluginError> {
        self.enforce_signature(dir)?;
        let (_, manifest) =
            crate::manifest::read_dir_manifest_with_sections(dir, &self.manifest_sections())?;
        self.load_dir_unchecked(manifest, dir, None)
    }

    /// 内存装载（测试 / 内嵌插件 / 在线安装前的沙盒试运行）。仅限
    /// source 模式：grain 产物从字节加载，无内存装载入口。
    ///
    /// 签名管不到本入口：脚本由调用方在内存里直接给出，没有目录可验。
    /// `require_signed` 下只应用于内嵌 / 测试代码——绝不把来自磁盘或
    /// 网络的未验签字节喂进来（那就成了绕过验签的后门）。
    pub fn load_source(&self, manifest_src: &str, script: &str) -> Result<String, PluginError> {
        let manifest = PluginManifest::parse(manifest_src)?;
        self.load_manifest_with_artifact(
            manifest,
            None,
            PluginArtifact::Source(script.into()),
            None,
        )
    }

    /// [`Self::load_source`] 的 KDL 写法：清单字符串按 `plugin.kdl` 解析。
    /// 同样仅限 source 模式，签名也管不到。
    pub fn load_source_kdl(&self, manifest_src: &str, script: &str) -> Result<String, PluginError> {
        let manifest =
            PluginManifest::parse_kdl_with_sections(manifest_src, &self.manifest_sections())?;
        self.load_manifest_with_artifact(
            manifest,
            None,
            PluginArtifact::Source(script.into()),
            None,
        )
    }

    /// 从 manifest + 目录装载（`load_dir` 去掉「读盘上 manifest」一步的
    /// 公开形态）。策略开启 `require_signed` 时同样验签——本入口若不验
    /// 就是绕过验签的后门；且传入的 `manifest` 必须与磁盘上被签名的
    /// 那份逐字段一致，否则「签名盖的是 A、加载的是调用方手里的 B」。
    pub fn load_manifest(
        &self,
        manifest: PluginManifest,
        dir: &Path,
    ) -> Result<String, PluginError> {
        if self.require_signed() {
            self.require_valid_signature(dir)?;
            let (manifest_path, on_disk) =
                crate::manifest::read_dir_manifest_with_sections(dir, &self.manifest_sections())?;
            if on_disk != manifest {
                return Err(PluginError::At {
                    path: manifest_path,
                    msg: Box::new(PluginError::Permission(
                        "require_signed 已开启：传入的 manifest 与磁盘上被签名的那份不一致".into(),
                    )),
                });
            }
        }
        self.load_dir_unchecked(manifest, dir, None)
    }

    /// 读入口产物并装载（验签已由各公开入口完成）。`previous` 是热重载前
    /// 同 id 插件的内存状态，有就回填进新实例。
    fn load_dir_unchecked(
        &self,
        manifest: PluginManifest,
        dir: &Path,
        previous: Option<rhai::Scope<'static>>,
    ) -> Result<String, PluginError> {
        let artifact = match manifest.distribution {
            crate::manifest::Distribution::Source => {
                let script_path = dir.join(&manifest.entry);
                let script =
                    std::fs::read_to_string(&script_path).map_err(|e| PluginError::At {
                        path: script_path,
                        msg: Box::new(e.into()),
                    })?;
                PluginArtifact::Source(script)
            }
            crate::manifest::Distribution::Grain => {
                // 约定：entry 保持逻辑入口名（如 main.rhai），产物派生为
                // `<entry>.rgrn`，函数表派生为 `<entry>.fns.json`（工具同款）。
                let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
                let bytes = std::fs::read(&artifact_path).map_err(|e| PluginError::At {
                    path: artifact_path.clone(),
                    msg: Box::new(e.into()),
                })?;
                // Program::read 内含字节码验证器 + ABI/Caps/格式版本校验，
                // 损坏或跨版本产物在此拒绝。
                let program = rhai::grain::Program::read(&bytes)
                    .map_err(|e| PluginError::Compile(format!("grain 产物加载失败: {e}")))?;
                let fn_table = crate::sign::read_fn_table(dir, &manifest.entry)?;
                PluginArtifact::Grain {
                    program: program.into_owned().into_shared(),
                    fn_table,
                }
            }
        };
        self.load_manifest_with_artifact(manifest, Some(dir.to_path_buf()), artifact, previous)
    }

    /// 装载。`previous` 只由热重载入口传入（[`Self::reload_script`]、
    /// [`Self::reload_from_dir`]）：新旧是同一份代码的先后版本，旧的内存
    /// 状态回填进新实例。普通的 `load_*` 不传，内存状态从头开始。
    fn load_manifest_with_artifact(
        &self,
        manifest: PluginManifest,
        dir: Option<PathBuf>,
        artifact: PluginArtifact,
        previous: Option<rhai::Scope<'static>>,
    ) -> Result<String, PluginError> {
        self.check_plugin_host(&manifest)?;
        // 版本策略：加宿主 API（向后兼容）不升版本号，manifest 声明的
        // 目标版本 ≤ 宿主版本即可加载；只有破坏性变更才升 PLUGIN_API_VERSION。
        if manifest.api_version == 0 || manifest.api_version > PLUGIN_API_VERSION {
            return Err(PluginError::ApiVersion {
                need: manifest.api_version,
                have: PLUGIN_API_VERSION,
            });
        }
        // 同 id 已加载：先卸载旧的（安装/重载语义）。
        if self.slot(&manifest.id).is_some() {
            self.unload(&manifest.id)?;
        }

        let plugin_id = manifest.id.clone();
        let (permissions, denied) =
            self.effective_permissions(&plugin_id, &manifest.permission_set());
        if !denied.is_empty() {
            push_log(
                &self.handles,
                &plugin_id,
                LogLevel::Warn,
                &format!("宿主没有授予权限 {denied:?}，对应的宿主函数不注册"),
            );
        }
        // 未知权限警告：自由字符串写错（如 "stoarge"）静默等于没申请，
        // 函数不存在，插件作者只会看到难懂的 Function not found——
        // 在加载期把话说明白。宿主自定义权限经 register_permission /
        // register_extension_kind / set_host_handler 登记后即已知；没登记的
        // 只警告不拒绝。
        let unknown: Vec<String> = {
            let host = lock_read(&self.handles.host_permissions);
            manifest
                .permissions
                .iter()
                .filter(|p| !crate::capabilities::permission_known(&host, p))
                .cloned()
                .collect()
        };
        if !unknown.is_empty() {
            let known_list: Vec<String> = {
                let host = lock_read(&self.handles.host_permissions);
                crate::capabilities::known_permissions()
                    .map(str::to_string)
                    .chain(host.iter().map(|(k, _)| k.to_string()))
                    .collect()
            };
            let msg = format!(
                "manifest 申请了未知权限 {unknown:?}（已知权限: {known_list:?}）；对应宿主函数不会存在"
            );
            push_log(&self.handles, &plugin_id, LogLevel::Warn, &msg);
        }
        let timer = Arc::new(crate::plugin::EngineTimer::new());
        // 入口脚本的函数表：编译之后填，登记类宿主函数用它校验 handler。
        let script_fns: Arc<RwLock<HashSet<String>>> = Arc::new(RwLock::new(HashSet::new()));
        lock_write(&self.handles.script_fns).insert(plugin_id.clone(), Arc::clone(&script_fns));
        let engine = crate::host_api::build_engine(
            &self.policy,
            &manifest,
            &permissions,
            &self.handles,
            &timer,
            &script_fns,
        );

        let (ast, program, fn_table) = match artifact {
            PluginArtifact::Source(script) => (
                engine.compile(&script).map_err(|e| {
                    lock_write(&self.handles.script_fns).remove(&plugin_id);
                    PluginError::Compile(e.to_string())
                })?,
                None,
                Vec::new(),
            ),
            PluginArtifact::Grain { program, fn_table } => {
                // 函数指针能力：编译函数只存在于本 program 的表内，原生
                // 函数（map/filter 等）拿不到——降级警告，不是拒绝。
                if program.makes_fn_pointers() {
                    push_log(
                        &self.handles,
                        &plugin_id,
                        LogLevel::Warn,
                        "grain 产物使用了函数指针：传给宿主函数（map/filter 等）时不可达",
                    );
                }
                // grain 模式无源码 AST；占位空 AST（execute 路径不走它）
                (
                    engine.compile(String::new()).expect("空脚本必编译通过"),
                    Some(program),
                    fn_table,
                )
            }
        };

        // grain 模式没有 AST，函数表取编译工具固化的 sidecar
        let defined: HashSet<String> = match &program {
            Some(_) => fn_table.iter().map(|f| f.name.clone()).collect(),
            None => ast.iter_functions().map(|f| f.name.to_string()).collect(),
        };
        let mut plugin = LoadedPlugin {
            stats: Arc::new(crate::plugin::StatsTable::default()),
            engine,
            ast,
            program,
            fn_table,
            scope: rhai::Scope::new(),
            timer,
            errors: VecDeque::new(),
            last_error: None,
            sites: HashMap::new(),
            denied,
            breaker_trips: 0,
            tripped_at: None,
            recovered_at: None,
            init_failed: false,
        };
        *lock_write(&script_fns) = defined;

        let stats = Arc::clone(&plugin.stats);
        // 顶层语句先执行（全局 let 生效），热重载的话把旧的内存状态回填
        // 进来，再跑版本迁移钩子、plugin_init，最后 plugin_enable。中途
        // 失败 = 这个插件不上架，它到此为止登记的扩展点一并撤掉。
        let restored = plugin.reset_scope().map(|()| match &previous {
            Some(previous) => restore_state(previous, &mut plugin.scope),
            None => 0,
        });
        if let Ok(restored) = &restored
            && *restored > 0
        {
            push_log(
                &self.handles,
                &plugin_id,
                LogLevel::Info,
                &format!("热重载：回填了 {restored} 个内存变量"),
            );
        }
        let inited = restored
            .and_then(|_| self.run_migrate(&mut plugin, &manifest))
            .and_then(|()| self.run_init(&mut plugin, &manifest))
            .and_then(|()| self.run_enable(&mut plugin, &manifest))
            .and_then(|()| self.ensure_state_within_budget(&mut plugin, "初始化"));
        if let Err(e) = inited {
            lock_write(&self.handles.registry).remove_plugin(&plugin_id);
            lock_write(&self.handles.script_fns).remove(&plugin_id);
            return Err(e);
        }

        push_log(
            &self.handles,
            &plugin_id,
            LogLevel::Info,
            &format!(
                "插件已加载 v{}{}",
                manifest.version,
                if plugin.program.is_some() {
                    "（grain 字节码）"
                } else {
                    ""
                }
            ),
        );
        lock_write(&self.plugins).insert(
            plugin_id.clone(),
            Arc::new(PluginSlot {
                manifest: Arc::new(manifest),
                dir,
                state: RwLock::new(PluginState::Active),
                exec: Mutex::new(plugin),
                stats,
            }),
        );
        self.push_event(HostEvent::Loaded {
            plugin_id: plugin_id.clone(),
        });
        Ok(plugin_id)
    }

    // ------------------------------------------------------------------
    // 生命周期
    // ------------------------------------------------------------------

    /// 卸载：best-effort 调 plugin_shutdown，摘除全部注册项，drop 引擎。
    pub fn unload(&self, plugin_id: &str) -> Result<(), PluginError> {
        let slot = lock_write(&self.plugins)
            .remove(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.to_string()))?;
        {
            let mut exec = lock(&slot.exec);
            if exec.has_fn("plugin_shutdown")
                && let Err(e) = exec.call(
                    &self.handles,
                    &slot.manifest,
                    self.policy.call_timeout,
                    "plugin_shutdown",
                    &[],
                )
            {
                push_log(
                    &self.handles,
                    plugin_id,
                    LogLevel::Warn,
                    &format!("plugin_shutdown 出错（忽略继续卸载）: {e}"),
                );
            }
            // 排在执行锁上的在途调用到此为止：之后一律按未启用处理。
            *lock_write(&slot.state) = PluginState::Disabled {
                reason: "已卸载".into(),
            };
        }
        lock_write(&self.handles.script_fns).remove(plugin_id);
        lock_write(&self.handles.registry).remove_plugin(plugin_id);
        push_log(&self.handles, plugin_id, LogLevel::Info, "插件已卸载");
        self.push_event(HostEvent::Unloaded {
            plugin_id: plugin_id.to_string(),
        });
        Ok(())
    }

    /// 禁用：摘除注册项，引擎与状态保留（storage 不清）。
    pub fn disable(&self, plugin_id: &str, reason: &str) -> Result<(), PluginError> {
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.into()))?;
        {
            let mut exec = lock(&slot.exec);
            notify_disabled(
                &self.handles,
                &slot.manifest,
                &mut exec,
                self.policy.call_timeout,
                reason,
            );
            // 手动禁用的插件不参与熔断自动恢复
            exec.tripped_at = None;
        }
        lock_write(&self.handles.registry).remove_plugin(plugin_id);
        *lock_write(&slot.state) = PluginState::Disabled {
            reason: reason.to_string(),
        };
        push_log(
            &self.handles,
            plugin_id,
            LogLevel::Warn,
            &format!("插件已禁用: {reason}"),
        );
        self.push_event(HostEvent::Disabled {
            plugin_id: plugin_id.to_string(),
            reason: reason.to_string(),
        });
        Ok(())
    }

    /// 重新启用，让插件重新登记扩展点。定义了 `plugin_enable` 的插件保留
    /// 停用期间的内存状态（顶层变量），只调 `plugin_enable`；没定义的照旧
    /// 清空内存状态、重跑脚本顶层和 `plugin_init`。熔断过的插件、上次
    /// 重新初始化失败的插件一律从头初始化（顶层、`plugin_init`、
    /// `plugin_enable` 都跑）：它的内存状态可能就是出问题的原因。
    /// 中途失败：留在禁用态，这次重登记的扩展点撤掉。
    pub fn enable(&self, plugin_id: &str) -> Result<(), PluginError> {
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.into()))?;
        let mut exec = lock(&slot.exec);
        // 手动启用：熔断簿记清零，退避从头算
        let was_tripped = exec.tripped_at.is_some();
        exec.breaker_trips = 0;
        exec.tripped_at = None;
        exec.recovered_at = None;
        exec.sites.clear();
        let keeps_state = !was_tripped && !exec.init_failed && exec.has_fn("plugin_enable");
        let inited = if keeps_state {
            self.run_enable(&mut exec, &slot.manifest)
        } else {
            exec.reset_scope()
                .and_then(|()| self.run_init(&mut exec, &slot.manifest))
                .and_then(|()| self.run_enable(&mut exec, &slot.manifest))
        };
        if let Err(e) = inited {
            lock_write(&self.handles.registry).remove_plugin(plugin_id);
            return Err(e);
        }
        exec.init_failed = false;
        *lock_write(&slot.state) = PluginState::Active;
        self.push_event(HostEvent::Enabled {
            plugin_id: plugin_id.to_string(),
        });
        Ok(())
    }

    /// 从磁盘目录完整重载（source / grain 通用）。入口产物预检失败
    /// （脚本编译错 / 字节码损坏 / 函数表缺失）时旧插件保持不变——与
    /// [`Self::reload_script`] 同语义，但字节码插件也能换产物热更新。
    ///
    /// 策略开启 `require_signed` 时第一步就验签：已签名插件在加载后被
    /// 改动（哪怕只是一行脚本）→ 签名失效 → 拒绝重载、旧版本继续运行。
    /// 否则热重载就是绕过验签的通道。
    pub fn reload_from_dir(&self, dir: &Path) -> Result<String, PluginError> {
        self.enforce_signature(dir)?;
        let (_, manifest) =
            crate::manifest::read_dir_manifest_with_sections(dir, &self.manifest_sections())?;
        // 预检：先验证磁盘上的新产物可加载，再动现有插件（避免"卸旧
        // 成功、装新失败"两头空）。
        match manifest.distribution {
            crate::manifest::Distribution::Source => {
                let script_path = dir.join(&manifest.entry);
                let script =
                    std::fs::read_to_string(&script_path).map_err(|e| PluginError::At {
                        path: script_path,
                        msg: Box::new(e.into()),
                    })?;
                crate::plugin::build_probe_engine(&self.policy)
                    .compile(&script)
                    .map_err(|e| PluginError::Compile(e.to_string()))?;
            }
            crate::manifest::Distribution::Grain => {
                let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
                let bytes = std::fs::read(&artifact_path).map_err(|e| PluginError::At {
                    path: artifact_path,
                    msg: Box::new(e.into()),
                })?;
                rhai::grain::Program::read(&bytes)
                    .map_err(|e| PluginError::Compile(format!("grain 产物加载失败: {e}")))?;
                crate::sign::read_fn_table(dir, &manifest.entry)?;
            }
        }
        let previous = self.previous_state(&manifest.id);
        let id = self.load_dir_unchecked(manifest, dir, previous)?;
        self.push_event(HostEvent::Reloaded {
            plugin_id: id.clone(),
        });
        Ok(id)
    }

    /// 热重载：同 manifest、新脚本。编译失败时旧插件保持不变（M3 关键语义）。
    /// grain 模式无源码、无重载——请重新走安装（或直接换 .rgrn 后重载目录）。
    ///
    /// 新脚本由调用方在内存里给出、无签名可验，所以策略开启
    /// `require_signed` 时直接拒绝——开发期请关闭该策略，或改走
    /// [`Self::reload_from_dir`]（会验签）。
    pub fn reload_script(&self, plugin_id: &str, new_script: &str) -> Result<String, PluginError> {
        if self.require_signed() {
            return Err(PluginError::Permission(
                "require_signed 已开启：不接受无签名可验的内存源码热重载".into(),
            ));
        }
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.into()))?;
        if lock(&slot.exec).program.is_some() {
            return Err(PluginError::Manifest(
                "grain 字节码插件不支持热重载（无源码），请重新安装".into(),
            ));
        }
        let manifest = (*slot.manifest).clone();
        let dir = slot.dir.clone();
        // 先验证新脚本可编译（与正式引擎同限额！默认引擎更紧会造成
        // "初载通过、重载被拒"），失败直接报错且不动旧插件。
        let probe = crate::plugin::build_probe_engine(&self.policy);
        probe
            .compile(new_script)
            .map_err(|e| PluginError::Compile(e.to_string()))?;
        let previous = self.previous_state(plugin_id);
        let id = self.load_manifest_with_artifact(
            manifest,
            dir,
            PluginArtifact::Source(new_script.into()),
            previous,
        )?;
        self.push_event(HostEvent::Reloaded {
            plugin_id: id.clone(),
        });
        Ok(id)
    }

    /// 热重载前的内存状态，拿来回填进新实例。插件没加载、或上次是被熔断
    /// 禁用的（内存状态可能就是出问题的原因）返回 None。
    fn previous_state(&self, plugin_id: &str) -> Option<rhai::Scope<'static>> {
        let slot = self.slot(plugin_id)?;
        let exec = lock(&slot.exec);
        (exec.tripped_at.is_none()).then(|| exec.scope.clone())
    }

    // ------------------------------------------------------------------
    // 签名
    // ------------------------------------------------------------------

    /// 目录的签名状态（按 `policy.trusted_signing_keys` 验）。只读目录、
    /// 不触发加载，也与 `require_signed` 无关——宿主界面展示 / 诊断用。
    pub fn signature_status(&self, dir: &Path) -> crate::sign::SignatureStatus {
        crate::sign::verify_dir_with_sections(
            dir,
            &self.policy.trusted_signing_keys,
            &self.manifest_sections(),
        )
    }

    /// `require_signed` 的验签闸门：策略关闭时直接放行。所有从磁盘目录
    /// 装载的公开入口（`load_dir` / `load_manifest` / `reload_from_dir`）
    /// 都过这里。
    fn enforce_signature(&self, dir: &Path) -> Result<(), PluginError> {
        if !self.require_signed() {
            return Ok(());
        }
        self.require_valid_signature(dir)
    }

    /// 无条件验签（`enforce_signature` 与安装包入口共用）：有效放行，
    /// 被拒返回 [`signature_error`]，路径 = 被验的目录。
    pub(crate) fn require_valid_signature(&self, dir: &Path) -> Result<(), PluginError> {
        match self.signature_status(dir) {
            crate::sign::SignatureStatus::Valid => Ok(()),
            status => Err(signature_error(dir.to_path_buf(), status)),
        }
    }
}

impl PluginHost {
    /// 跑 plugin_init（装载、重新启用、按新授权集重启共用）。没定义就跳过。
    pub(super) fn run_init(
        &self,
        exec: &mut LoadedPlugin,
        manifest: &PluginManifest,
    ) -> Result<(), PluginError> {
        if !exec.has_fn("plugin_init") {
            return Ok(());
        }
        exec.call(
            &self.handles,
            manifest,
            self.policy.call_timeout,
            "plugin_init",
            &[],
        )
        .map(|_| ())
        .map_err(|e| PluginError::Runtime(format!("plugin_init 失败: {e}")))?;
        // 初始化就撑爆状态的插件不上架，不留到第一次调用才发现
        let limit = self.policy.max_state_bytes;
        if limit > 0 && exec.state_exceeds(limit) {
            return Err(PluginError::Runtime(format!(
                "plugin_init 失败: 内存状态超过上限 {limit} 字节（max_state_bytes）"
            )));
        }
        Ok(())
    }

    /// 版本迁移钩子：插件定义了 `plugin_migrate(from)`，且上次记录的版本
    /// 与当前不同（首次安装时 from 是 `()`）时，在 plugin_init 之前调用。
    /// 成功后把当前版本记进插件私有存储的保留键 `sys.version`。出错的
    /// 插件不上架。
    fn run_migrate(
        &self,
        exec: &mut LoadedPlugin,
        manifest: &PluginManifest,
    ) -> Result<(), PluginError> {
        const VERSION_KEY: &str = "sys.version";
        if !exec.has_fn("plugin_migrate") {
            return Ok(());
        }
        let ns = (manifest.id.clone(), VERSION_KEY.to_string());
        let current = serde_json::json!(manifest.version);
        let previous = lock(&self.handles.storage).get(&ns);
        if previous.as_ref() == Some(&current) {
            return Ok(());
        }
        exec.call(
            &self.handles,
            manifest,
            self.policy.call_timeout,
            "plugin_migrate",
            &[previous.unwrap_or(serde_json::Value::Null)],
        )
        .map(|_| ())
        .map_err(|e| PluginError::Runtime(format!("plugin_migrate 失败: {e}")))?;
        lock(&self.handles.storage).set(ns, current);
        Ok(())
    }

    /// 按当前授权集重启插件：重建引擎（宿主函数按新权限集注册）。原本
    /// 活跃的从头初始化（顶层、plugin_init、plugin_enable）并重新登记
    /// 扩展点；原本禁用的只换引擎，保持禁用。重新初始化失败时插件留在
    /// 禁用态。
    pub(crate) fn restart(&self, plugin_id: &str) -> Result<(), PluginError> {
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.to_string()))?;
        let was_active = *lock_read(&slot.state) == PluginState::Active;
        lock_write(&self.handles.registry).remove_plugin(plugin_id);
        let (permissions, denied) =
            self.effective_permissions(plugin_id, &slot.manifest.permission_set());
        let timer = Arc::new(crate::plugin::EngineTimer::new());
        // 函数表随入口产物走，换引擎不变
        let script_fns = lock_read(&self.handles.script_fns)
            .get(plugin_id)
            .cloned()
            .unwrap_or_default();
        let engine = crate::host_api::build_engine(
            &self.policy,
            &slot.manifest,
            &permissions,
            &self.handles,
            &timer,
            &script_fns,
        );
        let mut exec = lock(&slot.exec);
        exec.engine = engine;
        exec.timer = timer;
        exec.denied = denied;
        if !was_active {
            return Ok(());
        }
        self.reinit(plugin_id, &slot, &mut exec, "授权变更后重新初始化失败")
    }

    /// 清空内存状态并从头初始化：重跑顶层脚本、`plugin_init`、
    /// `plugin_enable`，扩展点重新登记。调用方持有该插件的执行锁，并已
    /// 撤掉它原来的登记。失败时撤掉这次登记的扩展点，插件置为禁用态，
    /// 禁用原因是 `failure` 接错误全文；之后手动 `enable` 也会从头初始化。
    pub(super) fn reinit(
        &self,
        plugin_id: &str,
        slot: &PluginSlot,
        exec: &mut LoadedPlugin,
        failure: &str,
    ) -> Result<(), PluginError> {
        let inited = exec
            .reset_scope()
            .and_then(|()| self.run_init(exec, &slot.manifest))
            .and_then(|()| self.run_enable(exec, &slot.manifest));
        if let Err(e) = inited {
            lock_write(&self.handles.registry).remove_plugin(plugin_id);
            *lock_write(&slot.state) = PluginState::Disabled {
                reason: format!("{failure}: {e}"),
            };
            exec.init_failed = true;
            return Err(e);
        }
        exec.init_failed = false;
        Ok(())
    }

    /// 内存状态没超过 `max_state_bytes`；超了按初始化失败处理（回填的旧
    /// 状态、没有钩子的插件顶层语句撑出来的，都在这里兜住）。
    fn ensure_state_within_budget(
        &self,
        exec: &mut LoadedPlugin,
        what: &str,
    ) -> Result<(), PluginError> {
        let limit = self.policy.max_state_bytes;
        if limit > 0 && exec.state_exceeds(limit) {
            return Err(PluginError::Runtime(format!(
                "{what}失败: 内存状态超过上限 {limit} 字节（max_state_bytes）"
            )));
        }
        Ok(())
    }

    /// 每次激活时调 `plugin_enable`（装载和热重载时在 `plugin_init` 之后，
    /// 手动 `enable` 时单独调）。没定义就跳过。
    pub(super) fn run_enable(
        &self,
        exec: &mut LoadedPlugin,
        manifest: &PluginManifest,
    ) -> Result<(), PluginError> {
        if !exec.has_fn("plugin_enable") {
            return Ok(());
        }
        exec.call(
            &self.handles,
            manifest,
            self.policy.call_timeout,
            "plugin_enable",
            &[],
        )
        .map(|_| ())
        .map_err(|e| PluginError::Runtime(format!("plugin_enable 失败: {e}")))?;
        let limit = self.policy.max_state_bytes;
        if limit > 0 && exec.state_exceeds(limit) {
            return Err(PluginError::Runtime(format!(
                "plugin_enable 失败: 内存状态超过上限 {limit} 字节（max_state_bytes）"
            )));
        }
        Ok(())
    }
}

/// 把热重载前的内存状态回填进新实例：新旧都有的变量，类型一致且新脚本
/// 里不是常量的，用旧值覆盖新脚本的初始值。新代码删掉的变量丢掉，新加
/// 的变量保持新脚本的初始值，类型改了的也不回填（旧值对不上新代码）。
/// 返回回填的变量个数。
fn restore_state(previous: &rhai::Scope<'static>, scope: &mut rhai::Scope<'static>) -> usize {
    let mut restored = 0;
    for (name, _, value) in previous.iter_raw() {
        // 常量和新代码里没有的变量：get_mut 返回 None
        if let Some(current) = scope.get_mut(name)
            && current.type_name() == value.type_name()
        {
            *current = value.clone();
            restored += 1;
        }
    }
    restored
}

/// 禁用前通知插件：`plugin_disable(reason)`（可选）让它把内存里的状态
/// 存进 storage。best-effort，出错只记日志。
pub(crate) fn notify_disabled(
    handles: &HostHandles,
    manifest: &PluginManifest,
    exec: &mut LoadedPlugin,
    timeout: Option<std::time::Duration>,
    reason: &str,
) {
    if !exec.has_fn("plugin_disable") {
        return;
    }
    if let Err(e) = exec.call(
        handles,
        manifest,
        timeout,
        "plugin_disable",
        &[serde_json::json!(reason)],
    ) {
        tracing::warn!(target: "pluginkit", plugin = manifest.id, error = %e, "plugin_disable 出错（忽略，继续禁用）");
    }
}

/// 签名拒绝错误：`At { path, Signature { status } }`。外层带插件目录 /
/// zip 路径，内层是可判别的拒绝原因（宿主用
/// [`PluginError::signature_status`] 下钻，不要匹配字符串）。
pub(crate) fn signature_error(path: PathBuf, status: crate::sign::SignatureStatus) -> PluginError {
    PluginError::At {
        path,
        msg: Box::new(PluginError::Signature { status }),
    }
}
