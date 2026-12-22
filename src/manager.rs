//! Thread-safe task manager coordinating concurrent protocol downloads.

use crate::protocols;
use crate::types::{now_unix, DownloadOptions, Protocol, TaskControl, TaskSnapshot, TaskStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

struct TaskEntry {
    id: u64,
    source: String,
    protocol: Protocol,
    opts: DownloadOptions,
    status: TaskStatus,
    error: Option<String>,
    ctrl: Arc<TaskControl>,
    created_at: u64,
    updated_at: u64,
}

impl TaskEntry {
    fn snapshot(&self) -> TaskSnapshot {
        let file_name = self
            .ctrl
            .file_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let save_path = self
            .ctrl
            .save_path
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let message = self
            .ctrl
            .message
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        TaskSnapshot {
            id: self.id,
            source: self.source.clone(),
            protocol: self.protocol,
            file_name: if file_name.is_empty() {
                self.source
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("task")
                    .chars()
                    .take(48)
                    .collect()
            } else {
                file_name
            },
            save_path,
            status: self.status,
            downloaded: self.ctrl.downloaded.load(Ordering::Relaxed),
            total: self.ctrl.total.load(Ordering::Relaxed),
            speed_bps: if self.status == TaskStatus::Running {
                self.ctrl.speed_bps.load(Ordering::Relaxed)
            } else {
                0
            },
            connections: self.opts.connections,
            message,
            error: self.error.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Mutex<ManagerState>>,
    next_id: Arc<AtomicU64>,
    default_out_dir: Arc<Mutex<PathBuf>>,
    default_rate_bps: Arc<AtomicU64>,
    default_conns: Arc<AtomicU64>,
}

struct ManagerState {
    tasks: HashMap<u64, TaskEntry>,
    order: Vec<u64>,
}

impl DownloadManager {
    pub fn new(out_dir: PathBuf, connections: usize, max_rate_bps: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ManagerState {
                tasks: HashMap::new(),
                order: Vec::new(),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
            default_out_dir: Arc::new(Mutex::new(out_dir)),
            default_rate_bps: Arc::new(AtomicU64::new(max_rate_bps)),
            default_conns: Arc::new(AtomicU64::new(connections.clamp(1, 32) as u64)),
        }
    }

    pub fn out_dir(&self) -> PathBuf {
        self.default_out_dir
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn global_rate_bps(&self) -> u64 {
        self.default_rate_bps.load(Ordering::Relaxed)
    }

    pub fn default_connections(&self) -> usize {
        self.default_conns.load(Ordering::Relaxed) as usize
    }

    pub fn update_settings(&self, out_dir: Option<PathBuf>, max_rate_bps: Option<u64>, conns: Option<usize>) {
        if let Some(d) = out_dir {
            if let Ok(mut g) = self.default_out_dir.lock() {
                *g = d;
            }
        }
        if let Some(r) = max_rate_bps {
            self.default_rate_bps.store(r, Ordering::Relaxed);
            if let Ok(st) = self.inner.lock() {
                for entry in st.tasks.values() {
                    if entry.status == TaskStatus::Running {
                        entry.ctrl.set_rate_limit(r);
                    }
                }
            }
        }
        if let Some(c) = conns {
            self.default_conns.store(c.clamp(1, 32) as u64, Ordering::Relaxed);
        }
    }

    pub fn add_task(
        &self,
        source: String,
        file_name: Option<String>,
        connections: Option<usize>,
        max_rate_bps: Option<u64>,
    ) -> Result<TaskSnapshot, String> {
        let trimmed = source.trim().to_string();
        if trimmed.is_empty() {
            return Err("下载地址不能为空".to_string());
        }
        let protocol = Protocol::detect(&trimmed);
        if protocol == Protocol::Unknown {
            return Err(format!("未识别的协议或文件类型: {}", trimmed));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let rate = max_rate_bps.unwrap_or_else(|| self.global_rate_bps());
        let opts = DownloadOptions {
            out_dir: self.out_dir(),
            file_name: file_name.filter(|s| !s.trim().is_empty()),
            connections: connections.unwrap_or_else(|| self.default_connections()).clamp(1, 32),
            max_bytes_per_sec: rate,
            ..DownloadOptions::default()
        };
        let ctrl = TaskControl::new(rate);
        let now = now_unix();

        let entry = TaskEntry {
            id,
            source: trimmed.clone(),
            protocol,
            opts: opts.clone(),
            status: TaskStatus::Running,
            error: None,
            ctrl: Arc::clone(&ctrl),
            created_at: now,
            updated_at: now,
        };
        let snap = entry.snapshot();

        {
            let mut st = self.inner.lock().map_err(|_| "管理器锁异常".to_string())?;
            st.tasks.insert(id, entry);
            st.order.insert(0, id);
        }

        self.spawn_worker(id, trimmed, opts, ctrl);
        Ok(snap)
    }

    pub fn list(&self) -> Vec<TaskSnapshot> {
        let Ok(st) = self.inner.lock() else {
            return Vec::new();
        };
        st.order
            .iter()
            .filter_map(|id| st.tasks.get(id).map(|t| t.snapshot()))
            .collect()
    }

    pub fn pause(&self, id: u64) -> Result<(), String> {
        let mut st = self.inner.lock().map_err(|_| "管理器锁异常".to_string())?;
        let task = st.tasks.get_mut(&id).ok_or_else(|| "任务不存在".to_string())?;
        if task.status != TaskStatus::Running {
            return Ok(());
        }
        task.ctrl.paused.store(true, Ordering::Relaxed);
        task.status = TaskStatus::Paused;
        task.ctrl.speed_bps.store(0, Ordering::Relaxed);
        task.ctrl.set_message("已暂停（支持断点续传）");
        task.updated_at = now_unix();
        Ok(())
    }

    pub fn resume(&self, id: u64) -> Result<(), String> {
        let (source, opts, ctrl) = {
            let mut st = self.inner.lock().map_err(|_| "管理器锁异常".to_string())?;
            let task = st.tasks.get_mut(&id).ok_or_else(|| "任务不存在".to_string())?;
            if task.status == TaskStatus::Running || task.status == TaskStatus::Completed {
                return Ok(());
            }
            task.ctrl.paused.store(false, Ordering::Relaxed);
            task.ctrl.canceled.store(false, Ordering::Relaxed);
            task.error = None;
            task.status = TaskStatus::Running;
            task.ctrl.set_message("正在恢复下载…");
            task.updated_at = now_unix();
            (task.source.clone(), task.opts.clone(), Arc::clone(&task.ctrl))
        };
        self.spawn_worker(id, source, opts, ctrl);
        Ok(())
    }

    pub fn cancel(&self, id: u64) -> Result<(), String> {
        let mut st = self.inner.lock().map_err(|_| "管理器锁异常".to_string())?;
        let task = st.tasks.get_mut(&id).ok_or_else(|| "任务不存在".to_string())?;
        task.ctrl.canceled.store(true, Ordering::Relaxed);
        task.status = TaskStatus::Canceled;
        task.ctrl.speed_bps.store(0, Ordering::Relaxed);
        task.ctrl.set_message("已取消");
        task.updated_at = now_unix();
        Ok(())
    }

    pub fn remove(&self, id: u64) -> Result<(), String> {
        let mut st = self.inner.lock().map_err(|_| "管理器锁异常".to_string())?;
        if let Some(task) = st.tasks.remove(&id) {
            task.ctrl.canceled.store(true, Ordering::Relaxed);
        }
        st.order.retain(|&x| x != id);
        Ok(())
    }

    fn spawn_worker(&self, id: u64, source: String, opts: DownloadOptions, ctrl: Arc<TaskControl>) {
        let inner = Arc::clone(&self.inner);
        thread::spawn(move || {
            let res = protocols::dispatch(&source, &opts, &ctrl);
            if let Ok(mut st) = inner.lock() {
                if let Some(task) = st.tasks.get_mut(&id) {
                    task.updated_at = now_unix();
                    task.ctrl.speed_bps.store(0, Ordering::Relaxed);
                    match res {
                        Ok(outcome) => {
                            task.status = TaskStatus::Completed;
                            task.error = None;
                            task.ctrl.set_output(
                                &outcome.file_name,
                                &outcome.save_path.to_string_lossy(),
                            );
                            task.ctrl.set_message(outcome.message);
                        }
                        Err(err) => {
                            if ctrl.canceled.load(Ordering::Relaxed) {
                                task.status = TaskStatus::Canceled;
                                task.ctrl.set_message("任务已取消");
                            } else if ctrl.paused.load(Ordering::Relaxed) {
                                task.status = TaskStatus::Paused;
                                task.ctrl.set_message("已暂停（可断点续传）");
                            } else {
                                task.status = TaskStatus::Failed;
                                task.error = Some(err.clone());
                                task.ctrl.set_message(err);
                            }
                        }
                    }
                }
            }
        });
    }
}
