// SPDX-License-Identifier: GPL-2.0-or-later

//! Canon 数据生成（参考官方 GPL 过滤器链，替代 Canon 专有二进制）。
//!
//! 目标：不再依赖外部过滤器 SDK。见 [`docs/自研-Canon-数据生成.md`]。
//!
//! - [`raster`]：raster（RaS3）解析
//! - [`pwg`]：PWG 头构造 + Canon 版 PackBits

pub mod ij;
pub mod pwg;
pub mod raster;
pub mod tocnpwg;
