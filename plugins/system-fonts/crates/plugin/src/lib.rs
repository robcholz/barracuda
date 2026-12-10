//! The system fonts: the atlases every view on a display draws with for the
//! font slots it ships none for.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, format, rc::Rc, vec::Vec};
use barracuda_app_manager_plugin::{FontAtlases, SharedBytes, SystemFonts};
use barracuda_bulk_memory::BulkVec;
use barracuda_plugin::api::PluginContext;
use barracuda_plugin::manager::{
    Plugin, PluginFilesystem, PluginRegisterContext, PluginRequirements, PluginResult,
};
use barracuda_vfs::{FsError, ScopedVfs};
use core::{future::Future, pin::Pin};
use embedded_io_async::Read;

/// Where the atlases are in this Plugin's filesystem.
const FONTS: &str = "/resources/fonts";

/// Ships the system fonts in its `/resources/fonts` and hands them to the
/// `app-manager` Plugin's UI kit.
#[barracuda_plugin::macros::plugin]
pub struct SystemFontsPlugin;

impl SystemFontsPlugin {
    /// Creates the unregistered font set.
    #[must_use]
    pub const fn new<Builtins, Io>(_context: &mut PluginContext<Builtins, Io>) -> Self {
        Self
    }
}

impl Plugin for SystemFontsPlugin {
    const REQUIREMENTS: PluginRequirements =
        PluginRequirements::new().with_filesystem(PluginFilesystem::Private);

    fn register<Storage>(
        &mut self,
        context: &mut PluginRegisterContext<'_, Storage>,
    ) -> PluginResult<()>
    where
        Storage: barracuda_plugin::manager::PluginStorage,
    {
        let fonts = context.require::<SystemFonts>("app-manager")?;
        fonts.load_from(Rc::new(Atlases(context.filesystem()?.clone())));
        Ok(())
    }
}

/// Reads the atlases from this Plugin's own filesystem.
struct Atlases(ScopedVfs);

impl Atlases {
    /// Reads one atlas into bulk memory, where every view draws from it.
    async fn read(&self, path: &str) -> Result<SharedBytes, FsError> {
        let len = usize::try_from(self.0.len(path).await?).map_err(|_error| FsError::Io)?;
        let mut bytes = BulkVec::try_with_capacity(len).map_err(|_error| FsError::NoSpace)?;
        bytes.resize(len, 0);
        let mut file = self.0.open(path).await?;
        let mut filled = 0;
        while filled < len {
            match file.read(&mut bytes[filled..]).await? {
                0 => return Err(FsError::Io),
                read => filled += read,
            }
        }
        Ok(Rc::new(bytes))
    }
}

impl FontAtlases for Atlases {
    fn load(&self) -> Pin<Box<dyn Future<Output = Vec<SharedBytes>> + '_>> {
        Box::pin(async move {
            let mut names = match self.0.list_dir(FONTS).await {
                Ok(names) => names,
                Err(error) => {
                    log::warn!("system fonts: none under {FONTS}: {error:?}");
                    return Vec::new();
                }
            };
            names.retain(|name| name.starts_with("font-") && name.ends_with(".bin"));
            names.sort_unstable();
            let mut atlases = Vec::with_capacity(names.len());
            for name in names {
                match self.read(&format!("{FONTS}/{name}")).await {
                    Ok(atlas) => atlases.push(atlas),
                    Err(error) => log::warn!("system fonts: cannot read {name}: {error:?}"),
                }
            }
            atlases
        })
    }
}
