//! Fenêtre inscrite auprès du Shell (`IShellWindows`), comme une fenêtre de l'Explorateur Windows.
//!
//! « Afficher dans le dossier » (Edge, Chrome, beaucoup d'applis) appelle
//! `SHOpenFolderAndSelectItems` : Windows cherche une fenêtre de dossier qui montre ce dossier dans
//! `IShellWindows`, sinon ouvre le dossier (notre verbe par défaut) puis attend 20 s qu'une telle
//! fenêtre apparaisse (issue #2). On s'y inscrit donc avec le dossier de l'onglet actif ; Windows
//! remonte alors notre objet jusqu'à `IShellView::SelectItem`, qui nous donne le fichier à
//! sélectionner.
//!
//! Tout tourne sur un thread à part (COM multithread) : l'interface n'attend jamais l'Explorateur
//! Windows, et les appels entrants n'ont pas besoin de la boucle de messages. Toute erreur COM = on
//! continue sans rien afficher.

use crossbeam_channel::{Receiver, Sender, unbounded};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, E_POINTER, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Impl, IServiceProvider, IServiceProvider_Impl,
    IStream, ITypeInfo,
};
use windows::Win32::System::Ole::{IOleWindow_Impl, OLEMENUGROUPWIDTHS};
use windows::Win32::System::Variant::{InitVariantFromBuffer, VARIANT, VariantClear};
use windows::Win32::UI::Controls::{LPFNSVADDPROPSHEETPAGE, TBBUTTON};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FOLDERSETTINGS, IFolderView, IFolderView_Impl, ILCombine, ILFree, ILGetSize, IShellBrowser, IShellBrowser_Impl,
    IShellView, IShellView_Impl, IShellWindows, SHGetNameFromIDList, SHParseDisplayName, SID_STopLevelBrowser,
    SIGDN_FILESYSPATH, SWC_BROWSER, SWC_EXPLORER, ShellWindows, _SVGIO,
};
use windows::Win32::UI::WindowsAndMessaging::{HMENU, MSG};
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, Ref, Result, implement};

/// Reçoit le chemin complet du fichier que Windows demande de sélectionner.
pub type OnSelect = Arc<dyn Fn(PathBuf) + Send + Sync>;

/// État partagé par les objets COM (appelés depuis les threads RPC).
struct State {
    hwnd: isize,
    /// Dossier annoncé au Shell (le dernier `OnNavigate` réussi).
    folder: Mutex<PathBuf>,
    on_select: OnSelect,
}

/// PIDL libéré automatiquement.
struct Pidl(*mut ITEMIDLIST);
impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { ILFree(Some(self.0 as *const _)) };
    }
}

fn parse(path: &Path) -> Option<Pidl> {
    let w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None) }.ok()?;
    (!pidl.is_null()).then_some(Pidl(pidl))
}

/// VARIANT « tableau d'octets » contenant le PIDL (format attendu par `IShellWindows`).
/// À libérer par `VariantClear`.
fn pidl_variant(p: &Pidl) -> Option<VARIANT> {
    unsafe { InitVariantFromBuffer(p.0 as *const _, ILGetSize(Some(p.0 as *const _))) }.ok()
}

impl State {
    /// PIDL relatif au dossier annoncé → chemin complet.
    fn child_path(&self, child: *const ITEMIDLIST) -> Option<PathBuf> {
        if child.is_null() {
            return None;
        }
        let folder = self.folder.lock().ok()?.clone();
        let parent = parse(&folder)?;
        let full = Pidl(unsafe { ILCombine(Some(parent.0 as *const _), Some(child)) });
        if full.0.is_null() {
            return None;
        }
        let name = unsafe { SHGetNameFromIDList(full.0, SIGDN_FILESYSPATH) }.ok()?;
        let s = unsafe { name.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        s.map(PathBuf::from)
    }

    fn select(&self, child: *const ITEMIDLIST) {
        if let Some(p) = self.child_path(child) {
            (self.on_select)(p);
        }
    }
}

/// Objet inscrit dans `IShellWindows` : un IDispatch vide qui sait fournir le « navigateur ».
#[implement(IDispatch, IServiceProvider)]
struct Disp(Arc<State>);

/// Le « navigateur » (`IShellBrowser`) : sa fenêtre et sa vue active.
#[implement(IShellBrowser)]
struct Browser(Arc<State>);

/// La vue : seule la sélection compte.
#[implement(IShellView, IFolderView)]
struct View(Arc<State>);

/// Rend `obj` sous l'interface `riid` dans `ppv`.
unsafe fn give(obj: windows::core::IUnknown, riid: *const GUID, ppv: *mut *mut core::ffi::c_void) -> Result<()> {
    unsafe { obj.query(riid, ppv).ok() }
}

impl IDispatch_Impl for Disp_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }
    fn GetTypeInfo(&self, _: u32, _: u32) -> Result<ITypeInfo> {
        Err(E_NOTIMPL.into())
    }
    fn GetIDsOfNames(&self, _: *const GUID, _: *const PCWSTR, _: u32, _: u32, _: *mut i32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, _: i32, _: *const GUID, _: u32, _: DISPATCH_FLAGS, _: *const DISPPARAMS, _: *mut VARIANT, _: *mut EXCEPINFO, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IServiceProvider_Impl for Disp_Impl {
    fn QueryService(&self, service: *const GUID, riid: *const GUID, ppv: *mut *mut core::ffi::c_void) -> Result<()> {
        if ppv.is_null() || service.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };
        // SID_SShellBrowser vaut IID_IShellBrowser ; SID_SFolderView vaut IID_IFolderView.
        let s = unsafe { *service };
        if s == SID_STopLevelBrowser || s == IShellBrowser::IID {
            let b: IShellBrowser = Browser(self.0.clone()).into();
            unsafe { give(b.cast()?, riid, ppv) }
        } else if s == IFolderView::IID {
            let v: IShellView = View(self.0.clone()).into();
            unsafe { give(v.cast()?, riid, ppv) }
        } else {
            Err(E_NOINTERFACE.into())
        }
    }
}

impl IOleWindow_Impl for Browser_Impl {
    fn GetWindow(&self) -> Result<HWND> {
        Ok(HWND(self.0.hwnd as *mut _))
    }
    fn ContextSensitiveHelp(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IShellBrowser_Impl for Browser_Impl {
    fn InsertMenusSB(&self, _: HMENU, _: *mut OLEMENUGROUPWIDTHS) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetMenuSB(&self, _: HMENU, _: isize, _: HWND) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn RemoveMenusSB(&self, _: HMENU) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetStatusTextSB(&self, _: &PCWSTR) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn EnableModelessSB(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn TranslateAcceleratorSB(&self, _: *const MSG, _: u16) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn BrowseObject(&self, _: *const ITEMIDLIST, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetViewStateStream(&self, _: u32) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
    fn GetControlWindow(&self, _: u32) -> Result<HWND> {
        Err(E_NOTIMPL.into())
    }
    fn SendControlMsg(&self, _: u32, _: u32, _: WPARAM, _: LPARAM, _: *mut LRESULT) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn QueryActiveShellView(&self) -> Result<IShellView> {
        Ok(View(self.0.clone()).into())
    }
    fn OnViewWindowActive(&self, _: Ref<IShellView>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetToolbarItems(&self, _: *const TBBUTTON, _: u32, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IOleWindow_Impl for View_Impl {
    fn GetWindow(&self) -> Result<HWND> {
        Ok(HWND(self.0.hwnd as *mut _))
    }
    fn ContextSensitiveHelp(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

/// `SVSI_SELECT` : sans lui, l'appel ne fait que désélectionner.
const SVSI_SELECT: u32 = 0x1;

impl IShellView_Impl for View_Impl {
    fn TranslateAccelerator(&self, _: *const MSG) -> HRESULT {
        E_NOTIMPL
    }
    fn EnableModeless(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UIActivate(&self, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Refresh(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CreateViewWindow(&self, _: Ref<IShellView>, _: *const FOLDERSETTINGS, _: Ref<IShellBrowser>, _: *const RECT) -> Result<HWND> {
        Err(E_NOTIMPL.into())
    }
    fn DestroyViewWindow(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCurrentInfo(&self) -> Result<FOLDERSETTINGS> {
        Err(E_NOTIMPL.into())
    }
    fn AddPropertySheetPages(&self, _: u32, _: LPFNSVADDPROPSHEETPAGE, _: LPARAM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SaveViewState(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SelectItem(&self, pidl: *const ITEMIDLIST, flags: u32) -> Result<()> {
        if flags & SVSI_SELECT != 0 {
            self.0.select(pidl);
        }
        Ok(())
    }
    fn GetItemObject(&self, _: &_SVGIO, _: *const GUID, _: *mut *mut core::ffi::c_void) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IFolderView_Impl for View_Impl {
    fn GetCurrentViewMode(&self) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }
    fn SetCurrentViewMode(&self, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetFolder(&self, _: *const GUID, _: *mut *mut core::ffi::c_void) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Item(&self, _: i32) -> Result<*mut ITEMIDLIST> {
        Err(E_NOTIMPL.into())
    }
    fn ItemCount(&self, _: &_SVGIO) -> Result<i32> {
        Err(E_NOTIMPL.into())
    }
    fn Items(&self, _: &_SVGIO, _: *const GUID, _: *mut *mut core::ffi::c_void) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetSelectionMarkedItem(&self) -> Result<i32> {
        Err(E_NOTIMPL.into())
    }
    fn GetFocusedItem(&self) -> Result<i32> {
        Err(E_NOTIMPL.into())
    }
    fn GetItemPosition(&self, _: *const ITEMIDLIST) -> Result<POINT> {
        Err(E_NOTIMPL.into())
    }
    fn GetSpacing(&self, _: *mut POINT) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetDefaultSpacing(&self) -> Result<POINT> {
        Err(E_NOTIMPL.into())
    }
    fn GetAutoArrange(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SelectItem(&self, _: i32, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    /// Plusieurs éléments : chacun est montré à son tour (le dernier reste sélectionné).
    fn SelectAndPositionItems(&self, n: u32, pidls: *const *const ITEMIDLIST, _: *const POINT, flags: u32) -> Result<()> {
        if pidls.is_null() || flags & SVSI_SELECT == 0 {
            return Ok(());
        }
        for i in 0..n as usize {
            self.0.select(unsafe { *pidls.add(i) });
        }
        Ok(())
    }
}

/// Inscription auprès du Shell : retirée quand elle est lâchée.
pub struct Registration {
    sw: IShellWindows,
    cookies: Vec<i32>,
    state: Arc<State>,
}

impl Registration {
    /// À appeler sur un thread où COM est initialisé. On ne sait pas quelle classe cherche
    /// `SHOpenFolderAndSelectItems` (SWC_BROWSER chez RegShellWindow, SWC_EXPLORER chez Wine), et
    /// `FindWindowSW` ne trouve une fenêtre que sous sa classe exacte : on s'inscrit sous les deux.
    pub fn new(hwnd: isize, on_select: OnSelect) -> Option<Self> {
        let sw: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER) }.ok()?;
        let state = Arc::new(State { hwnd, folder: Mutex::new(PathBuf::new()), on_select });
        let disp: IDispatch = Disp(state.clone()).into();
        let cookies: Vec<i32> =
            [SWC_EXPLORER, SWC_BROWSER].into_iter().filter_map(|c| unsafe { sw.Register(&disp, hwnd as i32, c) }.ok()).collect();
        (!cookies.is_empty()).then_some(Registration { sw, cookies, state })
    }

    /// Annonce le dossier affiché. Un dossier sans PIDL (onglet « Récents ») garde l'ancien.
    pub fn navigate(&self, folder: &Path) -> bool {
        let Some(pidl) = parse(folder) else { return false };
        let Some(mut v) = pidl_variant(&pidl) else { return false };
        let mut ok = false;
        for &c in &self.cookies {
            ok |= unsafe { self.sw.OnNavigate(c, &v) }.is_ok();
        }
        unsafe {
            let _ = VariantClear(&mut v);
        }
        if ok {
            if let Ok(mut f) = self.state.folder.lock() {
                *f = folder.to_path_buf();
            }
        }
        ok
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        for &c in &self.cookies {
            let _ = unsafe { self.sw.Revoke(c) };
        }
    }
}

/// Fil de l'inscription, piloté par l'interface (qui ne fait que comparer un chemin par image).
pub struct ShellWin {
    tx: Sender<Option<PathBuf>>,
    last: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ShellWin {
    pub fn start(hwnd: isize, on_select: OnSelect) -> Self {
        let (tx, rx) = unbounded();
        let thread = std::thread::Builder::new().name("shellwin".into()).spawn(move || run(hwnd, on_select, rx)).ok();
        ShellWin { tx, last: PathBuf::new(), thread }
    }

    /// Dossier de l'onglet actif (n'envoie rien s'il n'a pas changé).
    pub fn set_folder(&mut self, folder: &Path) {
        if self.last != folder {
            self.last = folder.to_path_buf();
            let _ = self.tx.send(Some(self.last.clone()));
        }
    }
}

impl Drop for ShellWin {
    fn drop(&mut self) {
        let _ = self.tx.send(None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(hwnd: isize, on_select: OnSelect, rx: Receiver<Option<PathBuf>>) {
    // Depuis un conteneur d'app (MSIX), on ne s'inscrit pas (voir `winx::virtualized`).
    if crate::winx::virtualized() || unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return;
    }
    let mut reg = None;
    while let Ok(Some(folder)) = rx.recv() {
        if reg.is_none() {
            reg = Registration::new(hwnd, on_select.clone());
            if reg.is_none() {
                break;
            }
        }
        if let Some(r) = &reg {
            r.navigate(&folder);
        }
    }
    drop(reg);
    unsafe { CoUninitialize() };
}

#[cfg(test)]
mod tests {
    //! Sans effet visible : jamais de `SHOpenFolderAndSelectItems`, aucune fenêtre affichée.
    use super::*;
    use windows::Win32::UI::Shell::{ILFindLastID, SWFO_NEEDDISPATCH};
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE};
    use windows::core::w;

    /// Dossier temporaire unique avec un fichier dedans.
    fn sample(name: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("explorateur-test-shellwin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("à sélectionner.txt");
        std::fs::write(&f, b"x").unwrap();
        (d, f)
    }

    fn same(a: &Path, b: &Path) -> bool {
        std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
    }

    /// Le chemin que Windows emprunte : dispatch → service → navigateur → vue → SelectItem.
    fn select_through(disp: &IDispatch, hwnd: isize, file: &Path) {
        let sp: IServiceProvider = disp.cast().expect("IServiceProvider");
        let b: IShellBrowser = unsafe { sp.QueryService(&SID_STopLevelBrowser) }.expect("SID_STopLevelBrowser");
        assert_eq!(unsafe { b.GetWindow() }.expect("GetWindow").0 as isize, hwnd);
        let v = unsafe { b.QueryActiveShellView() }.expect("QueryActiveShellView");
        let pidl = parse(file).expect("PIDL du fichier");
        let child = unsafe { ILFindLastID(pidl.0) } as *const ITEMIDLIST;
        unsafe { v.SelectItem(std::ptr::null(), 0) }.expect("désélection");
        unsafe { v.SelectItem(child, 0x1 | 0x4 | 0x8 | 0x10) }.expect("SelectItem");
        let fv: IFolderView = v.cast().expect("IFolderView");
        unsafe { fv.SelectAndPositionItems(1, &child, None, 0x1) }.expect("SelectAndPositionItems");
    }

    #[test]
    fn shellwin_chaine_en_memoire() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let (dir, file) = sample("memoire");
        let (tx, rx) = unbounded();
        let state = Arc::new(State { hwnd: 0x1234, folder: Mutex::new(dir.clone()), on_select: Arc::new(move |p| tx.send(p).unwrap()) });
        let disp: IDispatch = Disp(state).into();
        select_through(&disp, 0x1234, &file);
        let got: Vec<PathBuf> = rx.try_iter().collect();
        assert_eq!(got.len(), 2, "{got:?}"); // la désélection n'envoie rien
        assert!(got.iter().all(|p| same(p, &file)), "{got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Inscription réelle auprès de l'Explorateur Windows, avec une fenêtre « message seulement »
    /// (jamais affichée) : Windows doit nous trouver pour ce dossier et nous mener au fichier.
    #[test]
    fn shellwin_inscription_shellwindows() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let (dir, file) = sample("shell");
        let hwnd = unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None)
        }
        .expect("fenêtre message");
        let (tx, rx) = unbounded();
        let Some(reg) = Registration::new(hwnd.0 as isize, Arc::new(move |p| tx.send(p).unwrap())) else {
            eprintln!("ShellWindows indisponible (pas d'Explorateur Windows) : test sauté");
            let _ = unsafe { DestroyWindow(hwnd) };
            return;
        };
        assert!(reg.navigate(&dir), "OnNavigate");
        let pidl = parse(&dir).unwrap();
        let mut v = pidl_variant(&pidl).unwrap();
        let empty = VARIANT::default();
        let mut found = None;
        for (name, class) in [("SWC_BROWSER", SWC_BROWSER), ("SWC_EXPLORER", SWC_EXPLORER)] {
            let mut h = 0i32;
            let r = unsafe { reg.sw.FindWindowSW(&v, &empty, class, &mut h, SWFO_NEEDDISPATCH) };
            let hit = r.is_ok() && h == hwnd.0 as i32;
            eprintln!("FindWindowSW {name} : {}", if hit { "trouvé" } else { "absent" });
            if hit {
                found = r.ok().or(found);
            }
        }
        let _ = unsafe { VariantClear(&mut v) };
        let disp = found.expect("fenêtre trouvée par FindWindowSW");
        select_through(&disp, hwnd.0 as isize, &file);
        let got = rx.try_recv().expect("chemin reçu");
        assert!(same(&got, &file), "{got:?}");
        drop(disp);
        drop(reg); // Revoke
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
