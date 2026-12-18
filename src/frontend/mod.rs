// Copyright (c) 2026 zhongzhaorui
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod iscsi_fallback;
#[cfg(windows)]
pub mod wnbd_ffi;

use crate::cache::CacheEngine;
use crate::config::{CacheConfig, FrontendKind};
use crate::error::Result;
use crate::frontend::iscsi_fallback::IscsiFallbackSession;
use std::sync::Arc;

pub enum ActiveFrontend {
    #[cfg(windows)]
    Wnbd(wnbd_ffi::WnbdSession),
    Iscsi(IscsiFallbackSession),
}

impl ActiveFrontend {
    pub fn start(
        engine: Arc<CacheEngine>,
        config: &CacheConfig,
        disk_number: u32,
    ) -> Result<Self> {
        let _instance_name = format!("turbodisk-disk{disk_number}");
        let iqn = format!("iqn.2026-12.io.turbodisk:disk{disk_number}");

        match config.frontend {
            FrontendKind::Wnbd => {
                #[cfg(windows)]
                {
                    let sess = wnbd_ffi::WnbdSession::start(
                        engine,
                        _instance_name,
                        config.dispatcher_threads,
                    )?;
                    return Ok(Self::Wnbd(sess));
                }
                #[cfg(not(windows))]
                {
                    Err(crate::error::TurboError::Unsupported(
                        "WNBD driver is Windows-only; use --frontend iscsi or bench-sim on macOS/Linux"
                            .to_string(),
                    ))
                }
            }
            FrontendKind::Iscsi => {
                let sess = IscsiFallbackSession::start(engine, config.iscsi_port, iqn)?;
                Ok(Self::Iscsi(sess))
            }
            FrontendKind::Auto => {
                #[cfg(windows)]
                {
                    if wnbd_ffi::is_wnbd_available() {
                        tracing::info!("WNBD driver detected -> starting high-performance WNBD frontend");
                        let sess = wnbd_ffi::WnbdSession::start(
                            engine,
                            _instance_name,
                            config.dispatcher_threads,
                        )?;
                        return Ok(Self::Wnbd(sess));
                    }
                    tracing::warn!(
                        "WNBD driver not found -> falling back to built-in loopback iSCSI frontend. \
                         For lowest latency on Win10 1809+/Win11, run scripts\\install-wnbd.ps1"
                    );
                }
                let sess = IscsiFallbackSession::start(engine, config.iscsi_port, iqn)?;
                Ok(Self::Iscsi(sess))
            }
        }
    }

    pub fn summary(&self) -> String {
        match self {
            #[cfg(windows)]
            Self::Wnbd(s) => format!(
                "WNBD (instance={}, virtual_disk={:?})",
                s.instance_name, s.virtual_disk_number
            ),
            Self::Iscsi(s) => format!(
                "Loopback iSCSI (127.0.0.1:{}, iqn={})",
                s.port, s.target_iqn
            ),
        }
    }

    pub fn stop(self) -> Result<()> {
        match self {
            #[cfg(windows)]
            Self::Wnbd(s) => s.stop(),
            Self::Iscsi(s) => s.stop(),
        }
    }
}
