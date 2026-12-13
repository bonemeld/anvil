//! CMake's find modules, done by Anvil: the targets of the modules (FindZLIB's ZLIB::ZLIB, FindOpenSSL's
//! OpenSSL::SSL) and of Qt's FindWrap* modules, which installed packages link but no package file defines, and the
//! packages of `[deps] x = { find = "OpenSSL" }`: their headers and libraries looked for as the modules look for them,
//! their versions read from their headers. And what a library archive says of itself: the DLL an import library
//! loads, and the compiler its C++ code was built with.

use crate::cmake_package::{Request, Session};
use crate::platform::Os;
use crate::util::slash;
use crate::vcpkg_tree::{ImportedFiles, ImportedTarget, Usage};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// A find module's target: the header and the libraries the module looks for (release names, then debug ones), the
/// targets it links, the system libraries a static build of it needs on Windows, and whether packages link it only
/// where it exists (`$<TARGET_NAME_IF_EXISTS:...>`, Qt's optional dependencies).
#[derive(Clone)]
pub(crate) struct FindModule {
    pub(crate) target: &'static str,
    header: Option<&'static str>,
    /// Folders under include/ the header may be in instead (libxml2 for libxml/xmlversion.h).
    header_folders: &'static [&'static str],
    names: &'static [&'static str],
    debug_names: &'static [&'static str],
    links: &'static [&'static str],
    windows_static_libraries: &'static [&'static str],
    /// Its pkg-config module.
    pkg_config: Option<&'static str>,
    /// glibc has it (iconv, gettext): on Linux its header alone will do.
    in_libc: bool,
    pub(crate) optional: bool,
}

// A target with nothing to look for: the base of the table's entries
const MODULE: FindModule = FindModule {
    target: "",
    header: None,
    header_folders: &[],
    names: &[],
    debug_names: &[],
    links: &[],
    windows_static_libraries: &[],
    pkg_config: None,
    in_libc: false,
    optional: false,
};

// The find modules' targets Anvil looks for itself (Threads, OpenMP, OpenGL and Vulkan are crate::vcpkg_tree's)
const FIND_MODULES: &[FindModule] = &[
    FindModule {
        target: "ZLIB::ZLIB",
        header: Some("zlib.h"),
        names: &["z", "zlib", "zdll", "zlib1", "zlibstatic"],
        debug_names: &["zlibd", "zlibd1", "zd", "zdlld", "zlibstaticd"],
        pkg_config: Some("zlib"),
        ..MODULE
    },
    FindModule {
        target: "PNG::PNG",
        header: Some("png.h"),
        header_folders: &["libpng16"],
        names: &["png", "libpng", "png16", "libpng16", "png16_static", "libpng16_static"],
        debug_names: &["pngd", "libpngd", "png16d", "libpng16d", "png16_staticd", "libpng16_staticd"],
        links: &["ZLIB::ZLIB"],
        pkg_config: Some("libpng"),
        ..MODULE
    },
    FindModule {
        target: "JPEG::JPEG",
        header: Some("jpeglib.h"),
        names: &["jpeg", "libjpeg", "jpeg-static"],
        debug_names: &["jpegd", "libjpegd", "jpeg-staticd"],
        pkg_config: Some("libjpeg"),
        ..MODULE
    },
    FindModule {
        target: "TIFF::TIFF",
        header: Some("tiff.h"),
        names: &["tiff", "libtiff", "tiff3", "libtiff3"],
        debug_names: &["tiffd", "libtiffd", "tiff3d", "libtiff3d"],
        pkg_config: Some("libtiff-4"),
        ..MODULE
    },
    FindModule {
        target: "GIF::GIF",
        header: Some("gif_lib.h"),
        names: &["gif", "libgif", "ungif", "libungif", "giflib", "giflib4"],
        debug_names: &["gifd", "libgifd"],
        ..MODULE
    },
    FindModule {
        target: "BZip2::BZip2",
        header: Some("bzlib.h"),
        names: &["bz2", "bzip2", "libbz2"],
        debug_names: &["bz2d", "bzip2d", "libbz2d"],
        pkg_config: Some("bzip2"),
        ..MODULE
    },
    FindModule {
        target: "LibLZMA::LibLZMA",
        header: Some("lzma.h"),
        names: &["lzma", "liblzma"],
        debug_names: &["lzmad", "liblzmad"],
        pkg_config: Some("liblzma"),
        ..MODULE
    },
    FindModule {
        target: "zstd::libzstd",
        header: Some("zstd.h"),
        names: &["zstd", "libzstd", "zstd_static", "libzstd_static"],
        debug_names: &["zstdd", "libzstdd", "zstd_staticd"],
        pkg_config: Some("libzstd"),
        ..MODULE
    },
    FindModule {
        target: "OpenSSL::Crypto",
        header: Some("openssl/crypto.h"),
        names: &["crypto", "libcrypto", "libeay32"],
        debug_names: &["cryptod", "libcryptod", "libeay32d"],
        windows_static_libraries: &["ws2_32", "crypt32", "advapi32", "user32"],
        pkg_config: Some("libcrypto"),
        ..MODULE
    },
    FindModule {
        target: "OpenSSL::SSL",
        header: Some("openssl/ssl.h"),
        names: &["ssl", "libssl", "ssleay32"],
        debug_names: &["ssld", "libssld", "ssleay32d"],
        links: &["OpenSSL::Crypto"],
        pkg_config: Some("libssl"),
        ..MODULE
    },
    FindModule {
        target: "CURL::libcurl",
        header: Some("curl/curl.h"),
        names: &["curl", "libcurl", "libcurl_imp", "curllib"],
        debug_names: &["curl-d", "libcurl-d", "libcurl_imp-d", "curld", "libcurld"],
        windows_static_libraries: &["ws2_32", "crypt32", "bcrypt", "advapi32", "wldap32", "normaliz"],
        pkg_config: Some("libcurl"),
        ..MODULE
    },
    FindModule {
        target: "protobuf::libprotobuf",
        header: Some("google/protobuf/message.h"),
        names: &["protobuf", "libprotobuf"],
        debug_names: &["protobufd", "libprotobufd"],
        links: &["Threads::Threads"],
        pkg_config: Some("protobuf"),
        ..MODULE
    },
    FindModule {
        target: "protobuf::libprotoc",
        header: Some("google/protobuf/compiler/code_generator.h"),
        names: &["protoc", "libprotoc"],
        debug_names: &["protocd", "libprotocd"],
        links: &["protobuf::libprotobuf"],
        ..MODULE
    },
    // The compiler: a program, `{program:<dep>/protoc}`
    FindModule {
        target: "protobuf::protoc",
        ..MODULE
    },
    FindModule {
        target: "Freetype::Freetype",
        header: Some("ft2build.h"),
        header_folders: &["freetype2"],
        names: &["freetype", "libfreetype", "freetype219", "freetype2"],
        debug_names: &["freetyped", "libfreetyped", "freetype219d"],
        pkg_config: Some("freetype2"),
        ..MODULE
    },
    FindModule {
        target: "SQLite::SQLite3",
        header: Some("sqlite3.h"),
        names: &["sqlite3", "libsqlite3", "sqlite"],
        debug_names: &["sqlite3d", "libsqlite3d"],
        pkg_config: Some("sqlite3"),
        ..MODULE
    },
    FindModule {
        target: "LibXml2::LibXml2",
        header: Some("libxml/xmlversion.h"),
        header_folders: &["libxml2"],
        names: &["xml2", "libxml2", "libxml2_a"],
        debug_names: &["xml2d", "libxml2d", "libxml2_ad"],
        windows_static_libraries: &["ws2_32", "bcrypt"],
        pkg_config: Some("libxml-2.0"),
        ..MODULE
    },
    FindModule {
        target: "EXPAT::EXPAT",
        header: Some("expat.h"),
        names: &["expat", "libexpat", "libexpatMD", "libexpatMT"],
        debug_names: &["expatd", "libexpatd", "libexpatdMD", "libexpatdMT"],
        pkg_config: Some("expat"),
        ..MODULE
    },
    FindModule {
        target: "GTest::gtest",
        header: Some("gtest/gtest.h"),
        names: &["gtest"],
        debug_names: &["gtestd"],
        links: &["Threads::Threads"],
        pkg_config: Some("gtest"),
        ..MODULE
    },
    FindModule {
        target: "GTest::gtest_main",
        header: Some("gtest/gtest.h"),
        names: &["gtest_main"],
        debug_names: &["gtest_maind"],
        links: &["GTest::gtest"],
        pkg_config: Some("gtest_main"),
        ..MODULE
    },
    FindModule {
        target: "GTest::gmock",
        header: Some("gmock/gmock.h"),
        names: &["gmock"],
        debug_names: &["gmockd"],
        links: &["GTest::gtest"],
        pkg_config: Some("gmock"),
        ..MODULE
    },
    FindModule {
        target: "GTest::gmock_main",
        header: Some("gmock/gmock.h"),
        names: &["gmock_main"],
        debug_names: &["gmock_maind"],
        links: &["GTest::gmock"],
        pkg_config: Some("gmock_main"),
        ..MODULE
    },
    FindModule {
        target: "Iconv::Iconv",
        header: Some("iconv.h"),
        names: &["iconv", "libiconv", "libiconv-2", "c"],
        debug_names: &["iconvd", "libiconvd"],
        in_libc: true,
        ..MODULE
    },
    FindModule {
        target: "Intl::Intl",
        header: Some("libintl.h"),
        names: &["intl", "libintl", "gnuintl", "libgnuintl"],
        debug_names: &["intld", "libintld"],
        in_libc: true,
        ..MODULE
    },
    FindModule {
        target: "XKB::XKB",
        header: Some("xkbcommon/xkbcommon.h"),
        names: &["xkbcommon"],
        pkg_config: Some("xkbcommon"),
        ..MODULE
    },
    FindModule {
        target: "Vulkan::Headers",
        header: Some("vulkan/vulkan.h"),
        ..MODULE
    },
    // Qt's: wrappers of the modules above, and checks that need no library where Anvil builds
    FindModule {
        target: "WrapVulkanHeaders::WrapVulkanHeaders",
        header: Some("vulkan/vulkan.h"),
        optional: true,
        ..MODULE
    },
    FindModule {
        target: "WrapOpenGL::WrapOpenGL",
        links: &["OpenGL::GL"],
        ..MODULE
    },
    FindModule {
        target: "WrapZLIB::WrapZLIB",
        links: &["ZLIB::ZLIB"],
        ..MODULE
    },
    FindModule {
        target: "WrapPNG::WrapPNG",
        links: &["PNG::PNG"],
        ..MODULE
    },
    FindModule {
        target: "WrapJpeg::WrapJpeg",
        links: &["JPEG::JPEG"],
        ..MODULE
    },
    FindModule {
        target: "WrapOpenSSL::WrapOpenSSL",
        links: &["OpenSSL::SSL"],
        ..MODULE
    },
    FindModule {
        target: "WrapOpenSSLHeaders::WrapOpenSSLHeaders",
        header: Some("openssl/ssl.h"),
        ..MODULE
    },
    FindModule {
        target: "WrapAtomic::WrapAtomic",
        ..MODULE
    },
    FindModule {
        target: "WrapRt::WrapRt",
        ..MODULE
    },
];

// FindX11's libraries: component, header, library and pkg-config module (X11::X11 is the base every other links)
const X11_LIBRARIES: &[(&str, &str, &str, &str)] = &[
    ("X11", "X11/Xlib.h", "X11", "x11"),
    ("Xau", "X11/Xauth.h", "Xau", "xau"),
    ("Xcomposite", "X11/extensions/Xcomposite.h", "Xcomposite", "xcomposite"),
    ("Xcursor", "X11/Xcursor/Xcursor.h", "Xcursor", "xcursor"),
    ("Xdamage", "X11/extensions/Xdamage.h", "Xdamage", "xdamage"),
    ("Xdmcp", "X11/Xdmcp.h", "Xdmcp", "xdmcp"),
    ("Xext", "X11/extensions/Xext.h", "Xext", "xext"),
    ("Xfixes", "X11/extensions/Xfixes.h", "Xfixes", "xfixes"),
    ("Xft", "X11/Xft/Xft.h", "Xft", "xft"),
    ("Xi", "X11/extensions/XInput2.h", "Xi", "xi"),
    ("Xinerama", "X11/extensions/Xinerama.h", "Xinerama", "xinerama"),
    ("Xmu", "X11/Xmu/Xmu.h", "Xmu", "xmu"),
    ("Xpm", "X11/xpm.h", "Xpm", "xpm"),
    ("Xrandr", "X11/extensions/Xrandr.h", "Xrandr", "xrandr"),
    ("Xrender", "X11/extensions/Xrender.h", "Xrender", "xrender"),
    ("Xss", "X11/extensions/scrnsaver.h", "Xss", "xscrnsaver"),
    ("Xt", "X11/Intrinsic.h", "Xt", "xt"),
    ("Xtst", "X11/extensions/XTest.h", "Xtst", "xtst"),
    ("Xv", "X11/extensions/Xvlib.h", "Xv", "xv"),
    ("Xxf86vm", "X11/extensions/xf86vmode.h", "Xxf86vm", "xxf86vm"),
    ("xcb", "xcb/xcb.h", "xcb", "xcb"),
    ("X11_xcb", "X11/Xlib-xcb.h", "X11-xcb", "x11-xcb"),
    ("ICE", "X11/ICE/ICE.h", "ICE", "ice"),
    ("SM", "X11/SM/SM.h", "SM", "sm"),
];

// Every target: the table's, then FindX11's
static ALL_MODULES: LazyLock<Vec<FindModule>> = LazyLock::new(|| {
    let mut modules = FIND_MODULES.to_vec();
    for (component, header, library, pkg_config) in X11_LIBRARIES {
        let target: &'static str = Box::leak(format!("X11::{component}").into_boxed_str());
        let links: &'static [&'static str] = if *component == "X11" { &[] } else { &["X11::X11"] };
        modules.push(FindModule {
            target,
            header: Some(header),
            names: std::slice::from_ref(library),
            links,
            pkg_config: Some(pkg_config),
            ..MODULE
        });
    }
    modules
});

/// How a find module's package's version is read from its headers (folders relative to the include folder found).
#[derive(Clone, Copy)]
pub(crate) enum VersionRule {
    /// `#define NAME "1.2.3"` (its first dotted numbers: "OpenSSL 1.1.1w" is 1.1.1).
    Text(&'static str, &'static str),
    /// `#define MAJOR 2`, then the minor and patch numbers.
    Parts(&'static str, [&'static str; 3]),
    /// `#define NAME 107400`: each part the number divided by a divisor, then modulo (0: none).
    Number(&'static str, &'static str, &'static [(u64, u64)]),
    /// A regex over the header's text whose first group is the version.
    Pattern(&'static str, &'static str),
}

/// What a find module package's components are.
pub(crate) enum Components {
    /// Its targets (component `SSL` is target `OpenSSL::SSL`), and those linked when none is asked for.
    Targets(&'static [&'static str], &'static [&'static str]),
    /// FindX11's libraries.
    X11,
    /// Boost's libraries: `headers`, else any `boost_<component>` library.
    Boost,
    /// FindPython's: Interpreter, Development (.Module, .Embed), NumPy.
    Python,
    /// One of Anvil's built-in system dependencies (`threads = "system"`), with the components it takes.
    System(&'static str, &'static [&'static str]),
}

/// A package CMake finds with its own find module (`find_package(OpenSSL)`), as `[deps] x = { find = "OpenSSL" }`
/// finds it.
pub(crate) struct ModulePackage {
    pub(crate) name: &'static str,
    /// Other names find_package knows it by (Python3).
    aliases: &'static [&'static str],
    pub(crate) components: Components,
    pub(crate) version: &'static [VersionRule],
    /// Variables naming its install prefix besides <Pkg>_ROOT, as the module reads them (OPENSSL_ROOT_DIR).
    pub(crate) hints: &'static [&'static str],
    pub(crate) vcpkg: Option<&'static str>,
    /// The CMake package its module tries first, as CMake's does (CURL, GTest, Protobuf, Boost).
    pub(crate) config: Option<&'static str>,
    /// Programs it has, by component: (component, file name), looked for in its prefix's bin/ and on PATH.
    pub(crate) programs: &'static [(&'static str, &'static str)],
    /// Where its Windows installers put it.
    pub(crate) windows_prefixes: &'static [&'static str],
    /// Its Homebrew formulas, which may be keg-only (`<brew prefix>/opt/<formula>`).
    pub(crate) homebrew: &'static [&'static str],
}

// The base of the package table's entries
const PACKAGE: ModulePackage = ModulePackage {
    name: "",
    aliases: &[],
    components: Components::Targets(&[], &[]),
    version: &[],
    hints: &[],
    vcpkg: None,
    config: None,
    programs: &[],
    windows_prefixes: &[],
    homebrew: &[],
};

// The packages of `find = "<Module>"`
const MODULE_PACKAGES: &[ModulePackage] = &[
    ModulePackage {
        name: "OpenSSL",
        components: Components::Targets(&["OpenSSL::SSL", "OpenSSL::Crypto"], &["OpenSSL::SSL", "OpenSSL::Crypto"]),
        version: &[
            VersionRule::Text("openssl/opensslv.h", "OPENSSL_VERSION_STR"),
            VersionRule::Text("openssl/opensslv.h", "OPENSSL_VERSION_TEXT"),
        ],
        hints: &["OPENSSL_ROOT_DIR"],
        vcpkg: Some("openssl"),
        windows_prefixes: &[
            "C:/Program Files/OpenSSL-Win64",
            "C:/Program Files/OpenSSL",
            "C:/OpenSSL-Win64",
            "C:/Program Files (x86)/OpenSSL-Win32",
            "C:/OpenSSL-Win32",
        ],
        homebrew: &["openssl@3", "openssl@1.1", "openssl"],
        ..PACKAGE
    },
    ModulePackage {
        name: "ZLIB",
        components: Components::Targets(&["ZLIB::ZLIB"], &["ZLIB::ZLIB"]),
        version: &[VersionRule::Text("zlib.h", "ZLIB_VERSION")],
        hints: &["ZLIB_ROOT"],
        vcpkg: Some("zlib"),
        windows_prefixes: &["C:/Program Files/zlib", "C:/Program Files (x86)/zlib"],
        homebrew: &["zlib"],
        ..PACKAGE
    },
    ModulePackage {
        name: "PNG",
        components: Components::Targets(&["PNG::PNG"], &["PNG::PNG"]),
        version: &[VersionRule::Text("png.h", "PNG_LIBPNG_VER_STRING")],
        vcpkg: Some("libpng"),
        homebrew: &["libpng"],
        ..PACKAGE
    },
    ModulePackage {
        name: "JPEG",
        components: Components::Targets(&["JPEG::JPEG"], &["JPEG::JPEG"]),
        version: &[
            VersionRule::Number("jpeglib.h", "JPEG_LIB_VERSION", &[(10, 0), (1, 10)]),
            VersionRule::Number("jconfig.h", "JPEG_LIB_VERSION", &[(10, 0), (1, 10)]),
        ],
        vcpkg: Some("libjpeg-turbo"),
        homebrew: &["jpeg-turbo"],
        ..PACKAGE
    },
    ModulePackage {
        name: "TIFF",
        components: Components::Targets(&["TIFF::TIFF"], &["TIFF::TIFF"]),
        version: &[
            VersionRule::Parts("tiffvers.h", ["TIFFLIB_MAJOR_VERSION", "TIFFLIB_MINOR_VERSION", "TIFFLIB_MICRO_VERSION"]),
            VersionRule::Pattern("tiffvers.h", r"LIBTIFF, Version ([0-9.]+)"),
        ],
        vcpkg: Some("tiff"),
        homebrew: &["libtiff"],
        ..PACKAGE
    },
    ModulePackage {
        name: "GIF",
        components: Components::Targets(&["GIF::GIF"], &["GIF::GIF"]),
        version: &[VersionRule::Parts("gif_lib.h", ["GIFLIB_MAJOR", "GIFLIB_MINOR", "GIFLIB_RELEASE"])],
        vcpkg: Some("giflib"),
        homebrew: &["giflib"],
        ..PACKAGE
    },
    ModulePackage {
        name: "CURL",
        components: Components::Targets(&["CURL::libcurl"], &["CURL::libcurl"]),
        version: &[VersionRule::Text("curl/curlver.h", "LIBCURL_VERSION")],
        vcpkg: Some("curl"),
        config: Some("CURL"),
        homebrew: &["curl"],
        ..PACKAGE
    },
    ModulePackage {
        name: "BZip2",
        components: Components::Targets(&["BZip2::BZip2"], &["BZip2::BZip2"]),
        version: &[VersionRule::Pattern("bzlib.h", r"bzip2/libbzip2 version ([0-9.]+)")],
        vcpkg: Some("bzip2"),
        homebrew: &["bzip2"],
        ..PACKAGE
    },
    ModulePackage {
        name: "LibLZMA",
        components: Components::Targets(&["LibLZMA::LibLZMA"], &["LibLZMA::LibLZMA"]),
        version: &[VersionRule::Parts(
            "lzma/version.h",
            ["LZMA_VERSION_MAJOR", "LZMA_VERSION_MINOR", "LZMA_VERSION_PATCH"],
        )],
        vcpkg: Some("liblzma"),
        homebrew: &["xz"],
        ..PACKAGE
    },
    ModulePackage {
        name: "ZSTD",
        aliases: &["zstd"],
        components: Components::Targets(&["zstd::libzstd"], &["zstd::libzstd"]),
        version: &[VersionRule::Parts(
            "zstd.h",
            ["ZSTD_VERSION_MAJOR", "ZSTD_VERSION_MINOR", "ZSTD_VERSION_RELEASE"],
        )],
        vcpkg: Some("zstd"),
        homebrew: &["zstd"],
        ..PACKAGE
    },
    ModulePackage {
        name: "Protobuf",
        components: Components::Targets(
            &["protobuf::libprotobuf", "protobuf::libprotoc", "protobuf::protoc"],
            &["protobuf::libprotobuf", "protobuf::protoc"],
        ),
        version: &[VersionRule::Number(
            "google/protobuf/stubs/common.h",
            "GOOGLE_PROTOBUF_VERSION",
            &[(1_000_000, 0), (1000, 1000), (1, 1000)],
        )],
        hints: &["Protobuf_ROOT"],
        vcpkg: Some("protobuf"),
        config: Some("protobuf"),
        programs: &[("protoc", "protoc")],
        homebrew: &["protobuf"],
        ..PACKAGE
    },
    ModulePackage {
        name: "Freetype",
        components: Components::Targets(&["Freetype::Freetype"], &["Freetype::Freetype"]),
        version: &[VersionRule::Parts(
            "freetype/freetype.h",
            ["FREETYPE_MAJOR", "FREETYPE_MINOR", "FREETYPE_PATCH"],
        )],
        vcpkg: Some("freetype"),
        homebrew: &["freetype"],
        ..PACKAGE
    },
    ModulePackage {
        name: "SQLite3",
        components: Components::Targets(&["SQLite::SQLite3"], &["SQLite::SQLite3"]),
        version: &[VersionRule::Text("sqlite3.h", "SQLITE_VERSION")],
        vcpkg: Some("sqlite3"),
        homebrew: &["sqlite"],
        ..PACKAGE
    },
    ModulePackage {
        name: "LibXml2",
        components: Components::Targets(&["LibXml2::LibXml2"], &["LibXml2::LibXml2"]),
        version: &[VersionRule::Text("libxml/xmlversion.h", "LIBXML_DOTTED_VERSION")],
        vcpkg: Some("libxml2"),
        homebrew: &["libxml2"],
        ..PACKAGE
    },
    ModulePackage {
        name: "EXPAT",
        components: Components::Targets(&["EXPAT::EXPAT"], &["EXPAT::EXPAT"]),
        version: &[VersionRule::Parts(
            "expat.h",
            ["XML_MAJOR_VERSION", "XML_MINOR_VERSION", "XML_MICRO_VERSION"],
        )],
        vcpkg: Some("expat"),
        homebrew: &["expat"],
        ..PACKAGE
    },
    ModulePackage {
        name: "GTest",
        components: Components::Targets(
            &["GTest::gtest", "GTest::gtest_main", "GTest::gmock", "GTest::gmock_main"],
            &["GTest::gtest", "GTest::gtest_main"],
        ),
        hints: &["GTEST_ROOT"],
        vcpkg: Some("gtest"),
        config: Some("GTest"),
        homebrew: &["googletest"],
        ..PACKAGE
    },
    ModulePackage {
        name: "Iconv",
        components: Components::Targets(&["Iconv::Iconv"], &["Iconv::Iconv"]),
        vcpkg: Some("libiconv"),
        homebrew: &["libiconv"],
        ..PACKAGE
    },
    ModulePackage {
        name: "Intl",
        components: Components::Targets(&["Intl::Intl"], &["Intl::Intl"]),
        vcpkg: Some("gettext"),
        homebrew: &["gettext"],
        ..PACKAGE
    },
    ModulePackage {
        name: "X11",
        components: Components::X11,
        vcpkg: Some("libx11"),
        ..PACKAGE
    },
    ModulePackage {
        name: "Boost",
        components: Components::Boost,
        version: &[VersionRule::Number(
            "boost/version.hpp",
            "BOOST_VERSION",
            &[(100_000, 0), (100, 1000), (1, 100)],
        )],
        hints: &["BOOST_ROOT", "BOOSTROOT"],
        config: Some("Boost"),
        windows_prefixes: &["C:/local", "C:/boost", "C:/Program Files/boost"],
        homebrew: &["boost"],
        ..PACKAGE
    },
    ModulePackage {
        name: "Python",
        aliases: &["Python3", "Python2"],
        components: Components::Python,
        hints: &["Python_ROOT_DIR", "Python3_ROOT_DIR"],
        vcpkg: Some("python3"),
        ..PACKAGE
    },
    ModulePackage {
        name: "Threads",
        components: Components::System("threads", &[]),
        ..PACKAGE
    },
    ModulePackage {
        name: "OpenGL",
        components: Components::System("opengl", &["OpenGL", "GL", "GLU", "EGL", "GLX"]),
        ..PACKAGE
    },
    ModulePackage {
        name: "OpenMP",
        components: Components::System("openmp", &["C", "CXX"]),
        ..PACKAGE
    },
    ModulePackage {
        name: "Vulkan",
        components: Components::System("vulkan", &[]),
        ..PACKAGE
    },
];

// Python's components
const PYTHON_COMPONENTS: &[&str] = &["Interpreter", "Development", "Development.Module", "Development.Embed", "NumPy"];

/// The compiler a library's C++ code was built for: MSVC, or GCC and Clang off MSVC's ABI (MinGW, Unix).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CxxAbi {
    Msvc,
    Gnu,
}

/// Where a find module's files are looked for, and for which build.
pub(crate) struct Search<'a> {
    pub(crate) session: &'a Session<'a>,
    /// Install prefixes, in order (the linking package's first).
    pub(crate) prefixes: Vec<PathBuf>,
    pub(crate) os: Os,
    pub(crate) msvc_abi: bool,
    pub(crate) debug: bool,
    /// Debian's multiarch folder (x86_64-linux-gnu), on Linux.
    pub(crate) architecture: Option<&'static str>,
    pub(crate) pointer_size: u32,
    /// Static libraries before shared ones (`static = true`, the modules' `<Pkg>_USE_STATIC_LIBS`).
    pub(crate) static_libraries: bool,
    /// MSVC's static C runtime (Boost's libraries are named for theirs).
    pub(crate) static_runtime: bool,
}

/// What a prefix holds of a find module package's targets: all of them, or why not (None: nothing of them).
pub(crate) type PrefixResult = Result<Vec<ImportedTarget>, Option<String>>;

/// The find module that defines target `name`, when Anvil knows it.
pub(crate) fn find_module(name: &str) -> Option<&'static FindModule> {
    ALL_MODULES.iter().find(|module| module.target == name)
}

/// The find module package of this name or alias (any case).
pub(crate) fn module_package(name: &str) -> Option<&'static ModulePackage> {
    MODULE_PACKAGES
        .iter()
        .find(|package| package.name.eq_ignore_ascii_case(name) || package.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name)))
}

/// The find module package whose imported targets have this target's namespace (`OpenSSL::SSL`, `SQLite::SQLite3`,
/// `ZLIB::ZLIB`, any case); not one of Anvil's system dependencies.
pub(crate) fn module_of_target(target: &str) -> Option<&'static ModulePackage> {
    let namespace = target.split("::").next().unwrap_or(target);
    let namespaces = |package: &ModulePackage| -> Vec<&'static str> {
        match &package.components {
            Components::Targets(targets, _) => targets.iter().filter_map(|target| target.split("::").next()).collect(),
            _ => Vec::new(),
        }
    };

    MODULE_PACKAGES
        .iter()
        .filter(|package| !matches!(package.components, Components::System(..)))
        .find(|package| {
            let names = [package.name].into_iter().chain(package.aliases.iter().copied()).chain(namespaces(package));
            names.into_iter().any(|name| name.eq_ignore_ascii_case(namespace))
        })
}

/// The names `find = "..."` takes, for messages.
pub(crate) fn module_names() -> Vec<&'static str> {
    MODULE_PACKAGES.iter().map(|package| package.name).collect()
}

impl FindModule {
    /// Its library's usual names, for messages: "z" and "zlib".
    pub(crate) fn library_names(&self) -> Vec<&'static str> {
        self.names.iter().take(2).copied().collect()
    }

    /// What the module looks for, for messages: "zlib.h and a library z, zlib or zdll".
    pub(crate) fn wanted(&self) -> String {
        let library = match self.names {
            [] => None,
            [only] => Some(format!("a library {only}")),
            [first @ .., last] => Some(format!("a library {} or {last}", first.join(", "))),
        };

        match (self.header, library) {
            (Some(header), Some(library)) => format!("{header} and {library}"),
            (Some(header), None) => header.to_string(),
            (None, Some(library)) => library,
            (None, None) => "files".to_string(),
        }
    }
}

impl ModulePackage {
    /// The components it takes, for messages and completion.
    pub(crate) fn component_names(&self) -> Vec<String> {
        match &self.components {
            Components::Targets(targets, _) => targets.iter().map(|target| short_name(target).to_string()).collect(),
            Components::X11 => X11_LIBRARIES.iter().map(|(component, ..)| component.to_string()).collect(),
            Components::Boost => vec!["headers".to_string(), "<library>, such as filesystem".to_string()],
            Components::Python => PYTHON_COMPONENTS.iter().map(|component| component.to_string()).collect(),
            Components::System(_, components) => components.iter().map(|component| component.to_string()).collect(),
        }
    }

    /// The targets of the components asked for (its default ones when none is), or the message naming one it lacks.
    pub(crate) fn targets(&self, components: &[String]) -> Result<Vec<String>, String> {
        let unknown = |component: &str| {
            let names = self.component_names();
            let hint = crate::util::did_you_mean(component, names.iter().map(String::as_str));
            Err(format!(
                "{} has no component `{component}`{hint}; its components: {}",
                self.name,
                names.join(", ")
            ))
        };

        let mut targets = Vec::new();
        match &self.components {
            Components::Targets(all, defaults) => {
                if components.is_empty() {
                    targets.extend(defaults.iter().map(|target| target.to_string()));
                }
                for component in components {
                    let found = all
                        .iter()
                        .find(|target| short_name(target) == component)
                        .or_else(|| all.iter().find(|target| short_name(target).eq_ignore_ascii_case(component)));
                    match found {
                        Some(target) => targets.push(target.to_string()),
                        None => return unknown(component),
                    }
                }
            }
            Components::X11 => {
                targets.push("X11::X11".to_string());
                for component in components {
                    match X11_LIBRARIES.iter().find(|(name, ..)| name.eq_ignore_ascii_case(component)) {
                        Some((name, ..)) => targets.push(format!("X11::{name}")),
                        None => return unknown(component),
                    }
                }
            }
            Components::Boost => {
                targets.push("Boost::headers".to_string());
                for component in components.iter().filter(|component| !matches!(component.as_str(), "headers" | "boost")) {
                    let valid = !component.is_empty() && component.chars().all(|character| character.is_ascii_alphanumeric() || character == '_');
                    if !valid {
                        return unknown(component);
                    }
                    targets.push(format!("Boost::{component}"));
                }
            }
            Components::Python => {
                if components.is_empty() {
                    targets.push("Python::Interpreter".to_string());
                }
                for component in components {
                    match PYTHON_COMPONENTS.iter().find(|name| name.eq_ignore_ascii_case(component)) {
                        Some(name) => targets.push(format!("Python::{name}")),
                        None => return unknown(component),
                    }
                }
            }
            Components::System(_, names) => {
                for component in components {
                    match names.iter().find(|name| name.eq_ignore_ascii_case(component)) {
                        Some(name) => targets.push(name.to_string()),
                        None => return unknown(component),
                    }
                }
            }
        }

        let mut seen = std::collections::HashSet::new();
        targets.retain(|target| seen.insert(target.clone()));
        Ok(targets)
    }

    /// The pkg-config modules of these targets, when each has one.
    pub(crate) fn pkg_config_modules(&self, targets: &[String]) -> Option<Vec<&'static str>> {
        let mut modules = Vec::new();
        for target in targets {
            let module = find_module(target)?;
            match (module.pkg_config, module.header) {
                (Some(name), _) => modules.push(name),
                (None, None) => {}
                (None, Some(_)) => return None,
            }
        }

        (!modules.is_empty()).then_some(modules)
    }

    /// Its first pkg-config module, for messages and `.pc` files' Requires.
    pub(crate) fn pkg_config(&self) -> Option<&'static str> {
        match &self.components {
            Components::Targets(_, defaults) => defaults.iter().find_map(|target| find_module(target)?.pkg_config),
            Components::X11 => Some("x11"),
            _ => None,
        }
    }
}

/// The component part of a target name (`SSL` of `OpenSSL::SSL`).
fn short_name(target: &str) -> &str {
    target.rsplit("::").next().unwrap_or(target)
}

/// The pkg-config module and vcpkg port of a package CMake finds only with its own Find module (any case).
pub(crate) fn module_only_package(name: &str) -> Option<(&'static str, Option<&'static str>, &'static str)> {
    let package = module_package(name).filter(|package| !matches!(package.components, Components::System(..)))?;
    Some((package.name, package.pkg_config(), package.vcpkg?))
}

/// The package's targets from the files in one install prefix: each target's header and library there, the package's
/// own targets they link too. With `by_name`, libraries are linked by name (`-lz`), as the system's of an SDK are.
pub(crate) fn targets_in(package: &ModulePackage, wanted: &[String], prefix: &Path, search: &Search, by_name: bool) -> PrefixResult {
    if matches!(package.components, Components::Boost) {
        return boost_targets_in(wanted, prefix, search);
    }

    // The targets asked for, then the package's own they link
    let mut names: Vec<String> = wanted.to_vec();
    let mut next = 0;
    while next < names.len() {
        if let Some(module) = find_module(&names[next]) {
            for link in module.links {
                let own = link.split("::").next() == names[next].split("::").next();
                if own && !names.iter().any(|name| name == link) {
                    names.push(link.to_string());
                }
            }
        }
        next += 1;
    }

    let mut targets = Vec::new();
    let mut found_any = false;
    for name in &names {
        let Some(module) = find_module(name) else { continue };
        match target_in(module, prefix, search, by_name) {
            Ok(target) => {
                found_any |= module.header.is_some() || !module.names.is_empty();
                targets.push(target);
            }
            Err(None) if !found_any => return Err(None),
            Err(None) => return Err(Some(format!("no {} for {name}", module.wanted()))),
            Err(Some(reason)) => return Err(Some(reason)),
        }
    }

    Ok(targets)
}

/// One target from the files in `prefix`: Err(None) when its header is not there, else why it cannot be used.
fn target_in(module: &FindModule, prefix: &Path, search: &Search, by_name: bool) -> Result<ImportedTarget, Option<String>> {
    let mut target = ImportedTarget::default();
    target.name = module.target.to_string();
    target.kind = "INTERFACE".to_string();
    target.links = module.links.iter().map(|link| link.to_string()).collect();
    target.link_items = target.links.clone();

    // Its header (a module with none, such as protoc's, is there wherever its package is)
    if let Some(header) = module.header {
        let Some(folder) = include_folder(header, module.header_folders, prefix, search) else {
            return Err(None);
        };
        if !by_name {
            target.include_values.push(slash(&folder));
        }
    }
    if module.names.is_empty() {
        return Ok(target);
    }

    // Its library, by name in an SDK, else its file
    let Some(library) = library_in(module, prefix, search) else {
        if module.in_libc && search.os == Os::Linux {
            return Ok(target);
        }
        let kind = if search.static_libraries { "static library" } else { "library" };
        let files: Vec<String> = module
            .names
            .iter()
            .flat_map(|name| library_files(name, search.os, search.msvc_abi, search.static_libraries))
            .filter(|file| !(search.static_libraries && file.ends_with(".dll.a")))
            .collect();
        return Err(Some(format!(
            "{} has {} but no {kind} this toolchain links ({} in lib/)",
            slash(prefix),
            module.header.unwrap_or("its header"),
            files.join(", ")
        )));
    };
    if by_name {
        let stem = library.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        target.link_items.push(stem.strip_prefix("lib").unwrap_or(&stem).to_string());
        return Ok(target);
    }
    let note = add_library(&mut target, module, library, search);
    if let Some(note) = note {
        search.session.warn(note);
    }

    Ok(target)
}

/// The folder a header is in under `prefix`: include/, its folders for the header (include/libxml2), Debian's
/// multiarch include folder.
fn include_folder(header: &str, header_folders: &[&str], prefix: &Path, search: &Search) -> Option<PathBuf> {
    let include = prefix.join("include");
    let mut folders = vec![include.clone()];
    folders.extend(header_folders.iter().map(|folder| include.join(folder)));
    if let Some(architecture) = search.architecture {
        folders.push(include.join(architecture));
    }

    folders.into_iter().find(|folder| search.session.is_file(&folder.join(header)))
}

/// The first library file of the module's names in the prefix's library folders: for a build linking debug
/// libraries, vcpkg's debug/lib first and the debug names before the others; static libraries alone when the search
/// wants them.
fn library_in(module: &FindModule, prefix: &Path, search: &Search) -> Option<PathBuf> {
    let names: Vec<&str> = match search.debug {
        true => module.debug_names.iter().chain(module.names).copied().collect(),
        false => module.names.to_vec(),
    };

    for folder in library_folders(prefix, search) {
        for name in &names {
            for file in library_files(name, search.os, search.msvc_abi, search.static_libraries) {
                let file = folder.join(file);
                if !search.session.is_file(&file) {
                    continue;
                }
                let import = search.os == Os::Windows && search.session.watch(&file) && import_library_dll(&file).is_some();
                if search.static_libraries && import {
                    continue;
                }
                return Some(file);
            }
        }
    }

    None
}

/// A prefix's library folders, in the order a find module searches them.
fn library_folders(prefix: &Path, search: &Search) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if search.debug {
        folders.push(prefix.join("debug/lib"));
    }
    if let Some(architecture) = search.architecture {
        folders.push(prefix.join("lib").join(architecture));
    }
    if search.pointer_size == 8 && search.os != Os::Windows {
        folders.push(prefix.join("lib64"));
    }
    folders.push(prefix.join("lib"));

    folders
}

/// The version a package's headers in `include` folders give, by its rules, the first that reads.
pub(crate) fn read_version(package: &ModulePackage, includes: &[PathBuf], session: &Session) -> Option<String> {
    static DEFINE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?m)^\s*#\s*define\s+(\w+)\s+(.+?)\s*$"#).unwrap());
    static NUMBERS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\d+(?:\.\d+)*").unwrap());

    for rule in package.version {
        let header = match rule {
            VersionRule::Text(header, _) | VersionRule::Parts(header, _) | VersionRule::Number(header, ..) | VersionRule::Pattern(header, _) => {
                header
            }
        };
        let Some(text) = includes.iter().find_map(|folder| session.text(&folder.join(header))) else {
            continue;
        };
        let define = |name: &str| {
            DEFINE
                .captures_iter(&text)
                .find(|captures| &captures[1] == name)
                .map(|captures| captures[2].trim_matches('"').to_string())
        };

        let version = match rule {
            VersionRule::Text(_, name) => define(name).and_then(|value| NUMBERS.find(&value).map(|found| found.as_str().to_string())),
            VersionRule::Parts(_, names) => {
                let parts: Option<Vec<String>> = names
                    .iter()
                    .map(|name| define(name).filter(|value| value.parse::<u64>().is_ok()))
                    .collect();
                parts.map(|parts| parts.join("."))
            }
            VersionRule::Number(_, name, groups) => {
                define(name)
                    .and_then(|value| value.trim_end_matches(['L', 'l']).parse::<u64>().ok())
                    .map(|number| {
                        let parts: Vec<String> = groups
                            .iter()
                            .map(|(divisor, modulo)| {
                                let part = number / divisor;
                                if *modulo == 0 { part } else { part % modulo }.to_string()
                            })
                            .collect();
                        parts.join(".")
                    })
            }
            VersionRule::Pattern(_, pattern) => regex::Regex::new(pattern)
                .ok()
                .and_then(|regex| regex.captures(&text).map(|captures| captures[1].trim_end_matches('.').to_string())),
        };
        if version.is_some() {
            return version;
        }
    }

    None
}

/// A find module's target made from the files found for it, and a note when a DLL it loads was found nowhere. None
/// when its header or library is not there.
pub(crate) fn module_target(module: &FindModule, search: &Search) -> Option<(ImportedTarget, Option<String>)> {
    let mut target = ImportedTarget::default();
    target.name = module.target.to_string();
    target.kind = "INTERFACE".to_string();
    target.links = module.links.iter().map(|link| link.to_string()).collect();
    target.link_items = target.links.clone();

    // Its header's folder (Vulkan's in the SDK VULKAN_SDK names first)
    if let Some(header) = module.header {
        let mut prefixes = search.prefixes.clone();
        if header.starts_with("vulkan/") {
            if let Some(sdk) = search.session.variable("VULKAN_SDK").filter(|sdk| !sdk.is_empty()) {
                prefixes.insert(0, PathBuf::from(sdk));
            }
        }
        let folder = prefixes
            .iter()
            .find_map(|prefix| include_folder(header, module.header_folders, prefix, search));
        match folder {
            Some(folder) => target.include_values.push(slash(&folder)),
            None if module.names.is_empty() => return None,
            None => {}
        }
    }
    if module.names.is_empty() {
        return Some((target, None));
    }

    // Its library
    let library = find_library(module, search)?;
    let note = add_library(&mut target, module, library, search);

    Some((target, note))
}

/// Gives a target its library file: an import library's DLL is copied beside the programs; a static library brings
/// the system libraries it needs. Returns a note when the DLL was found nowhere.
fn add_library(target: &mut ImportedTarget, module: &FindModule, library: PathBuf, search: &Search) -> Option<String> {
    let mut files = ImportedFiles {
        languages: Some(vec!["C".to_string()]),
        ..Default::default()
    };
    let mut note = None;
    let name = library.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let import = match search.os {
        Os::Windows if (name.ends_with(".lib") || name.ends_with(".dll.a")) && search.session.watch(&library) => import_library_dll(&library),
        _ => None,
    };
    target.has_library = true;
    if let Some(dll) = import {
        target.kind = "SHARED".to_string();
        files.import_library = Some(library.clone());
        files.location = dll_beside(&library, &dll, search.session);
        // Elsewhere on PATH, it loads: the result then depends on PATH
        let on_path = || search.session.variable("PATH").is_some() && crate::util::which(&dll).is_some();
        if files.location.is_none() && !on_path() {
            note = Some(format!(
                "{} loads {dll}, which is neither in the package's bin folder nor on PATH: programs will not start without it",
                slash(&library)
            ));
        }
    } else if name.ends_with(".so") || name.ends_with(".dylib") || name.ends_with(".tbd") {
        target.kind = "SHARED".to_string();
        files.location = Some(library);
    } else {
        target.kind = "STATIC".to_string();
        files.location = Some(library);
        if search.os == Os::Windows {
            target
                .link_items
                .extend(module.windows_static_libraries.iter().map(|library| library.to_string()));
        }
    }
    target.files.push(files);

    note
}

/// The first library file of the module's names in the prefixes' library folders: for a build linking debug libraries,
/// vcpkg's debug/lib first and the debug names before the others.
fn find_library(module: &FindModule, search: &Search) -> Option<PathBuf> {
    search.prefixes.iter().find_map(|prefix| library_in(module, prefix, search))
}

/// The files a library of this name may be, in the order the linker would take them (static ones first when they are
/// wanted).
fn library_files(name: &str, os: Os, msvc_abi: bool, static_first: bool) -> Vec<String> {
    match (os, static_first) {
        (Os::Windows, _) if msvc_abi => vec![format!("{name}.lib")],
        (Os::Windows, false) => vec![format!("lib{name}.dll.a"), format!("lib{name}.a"), format!("{name}.lib")],
        (Os::Windows, true) => vec![format!("lib{name}.a"), format!("{name}.lib")],
        (Os::Linux, false) => vec![format!("lib{name}.so"), format!("lib{name}.a")],
        (Os::Linux, true) => vec![format!("lib{name}.a"), format!("lib{name}.so")],
        (Os::Macos, false) => vec![format!("lib{name}.dylib"), format!("lib{name}.tbd"), format!("lib{name}.a")],
        (Os::Macos, true) => vec![format!("lib{name}.a"), format!("lib{name}.dylib"), format!("lib{name}.tbd")],
    }
}

/// Boost from the files in `prefix`: its headers (include/, include/boost-1_86/, or the prefix itself as Boost's
/// source tree has them), and a library per component (`libboost_<c>[-tags].a`; with MSVC the one Boost's auto-link
/// would pick for the build's runtime, linked by name with auto-link off).
fn boost_targets_in(wanted: &[String], prefix: &Path, search: &Search) -> PrefixResult {
    let include = prefix.join("include");
    let mut includes = vec![include.clone(), prefix.to_path_buf()];
    let mut versioned: Vec<PathBuf> = search
        .session
        .entries(&include)
        .iter()
        .filter(|entry| entry.folder && entry.name.starts_with("boost-"))
        .map(|entry| include.join(&entry.name))
        .collect();
    versioned.sort();
    includes.splice(1..1, versioned.into_iter().rev());
    let Some(include) = includes
        .into_iter()
        .find(|folder| search.session.is_file(&folder.join("boost/version.hpp")))
    else {
        return Err(None);
    };
    let version = read_version(module_package("Boost").unwrap(), std::slice::from_ref(&include), search.session).unwrap_or_default();
    let version_tag = version.split('.').take(2).collect::<Vec<_>>().join("_");

    let mut headers = ImportedTarget::default();
    headers.name = "Boost::headers".to_string();
    headers.kind = "INTERFACE".to_string();
    headers.include_values.push(slash(&include));
    if search.msvc_abi && search.os == Os::Windows {
        headers.define_values.push("BOOST_ALL_NO_LIB".to_string());
    }
    let mut targets = vec![headers];

    // Each library: its folders are lib/ (and the like) and Boost's own stage/lib and lib64-msvc-*
    let mut folders = library_folders(prefix, search);
    folders.push(prefix.join("stage/lib"));
    folders.extend(
        search
            .session
            .entries(prefix)
            .iter()
            .filter(|entry| entry.folder && entry.name.starts_with("lib") && entry.name.contains("-msvc-"))
            .map(|entry| prefix.join(&entry.name)),
    );
    for target_name in wanted.iter().filter(|name| *name != "Boost::headers") {
        let component = short_name(target_name);
        let mut target = ImportedTarget::default();
        target.name = target_name.clone();
        target.kind = "INTERFACE".to_string();
        target.links = vec!["Boost::headers".to_string()];
        target.link_items = target.links.clone();

        let library = folders.iter().find_map(|folder| boost_library(folder, component, &version_tag, search));
        let Some(library) = library else {
            let runtime = match search.msvc_abi && search.os == Os::Windows {
                true => format!(
                    " for this build's runtime (-mt{}-x{}-{version_tag})",
                    boost_runtime_tag(search),
                    search.pointer_size * 8
                ),
                false => String::new(),
            };
            return Err(Some(format!(
                "{} has Boost {version}'s headers but no library boost_{component}{runtime}",
                slash(prefix)
            )));
        };
        if let Some(note) = add_library(&mut target, &MODULE, library, search) {
            search.session.warn(note);
        }

        // Auto-link off (Boost::headers' BOOST_ALL_NO_LIB): the library linked is the one found
        if search.msvc_abi && search.os == Os::Windows && target.kind == "SHARED" {
            target.define_values.push(format!("BOOST_{}_DYN_LINK", component.to_uppercase()));
        }
        targets.push(target);
    }

    Ok(targets)
}

/// Boost's tag for MSVC's runtime the build uses: `-s` static, `-gd` debug, `-sgd` both.
fn boost_runtime_tag(search: &Search) -> &'static str {
    match (search.static_runtime, search.debug) {
        (true, true) => "-sgd",
        (true, false) => "-s",
        (false, true) => "-gd",
        (false, false) => "",
    }
}

/// A Boost library of `component` in `folder`: `libboost_<c>.so/.a`, tagged ones (`-mt`, MinGW's `-mgw13-mt-x64-1_86`);
/// with MSVC, `boost_<c>-vc143-mt[-gd]-x64-1_86.lib` (a DLL's) or `libboost_<c>-...` (static), as the build wants.
fn boost_library(folder: &Path, component: &str, version_tag: &str, search: &Search) -> Option<PathBuf> {
    let entries = search.session.entries(folder);
    let files: Vec<&str> = entries.iter().filter(|entry| !entry.folder).map(|entry| entry.name.as_str()).collect();

    if search.msvc_abi && search.os == Os::Windows {
        let tail = format!("-mt{}-x{}-{version_tag}.lib", boost_runtime_tag(search), search.pointer_size * 8);
        let kinds: &[&str] = if search.static_libraries {
            &["libboost_"]
        } else {
            &["boost_", "libboost_"]
        };
        return kinds.iter().find_map(|kind| {
            let start = format!("{kind}{component}-vc");
            files
                .iter()
                .find(|file| file.starts_with(&start) && file.ends_with(&tail))
                .map(|file| folder.join(file))
        });
    }

    let stem = format!("libboost_{component}");
    let extensions = library_files("x", search.os, false, search.static_libraries);
    for extension in extensions.iter().map(|file| file.trim_start_matches("libx")) {
        for file in &files {
            let tagged = file
                .strip_prefix(&stem)
                .is_some_and(|rest| rest.ends_with(extension) && (rest == extension || rest.starts_with('-')));
            if tagged {
                return Some(folder.join(file));
            }
        }
    }

    None
}

/// What FindPython gives for the components `targets` names (`Python::Interpreter`, `Python::Development.Embed`):
/// read from the first interpreter that suits (the version asked for, Python2's or Python3's major version), run once
/// with sysconfig's questions. The interpreter is `python` (protoc's kind: a program), its headers and library the
/// development components'; on macOS, extension modules leave Python's symbols to the interpreter.
pub(crate) fn python(request: &Request, targets: &[String], wanted: Option<&[u64]>, search: &Search) -> Result<Usage, String> {
    let major = match request.package.to_ascii_lowercase().as_str() {
        "python3" => Some(3),
        "python2" => Some(2),
        _ => wanted.and_then(|wanted| wanted.first().copied()),
    };
    let numpy = targets.iter().any(|target| target.ends_with("::NumPy"));

    // The first interpreter of the right version
    let mut rejected = Vec::new();
    let mut tried = Vec::new();
    let mut found = None;
    for (program, arguments) in python_candidates(request, major, search) {
        tried.push(slash(&program));
        let Some(answers) = ask_python(&program, &arguments, numpy) else {
            rejected.push(format!("{} did not answer sysconfig's questions", slash(&program)));
            continue;
        };
        let version = answers["version"].as_str().unwrap_or_default().to_string();
        let numbers: Vec<u64> = version.split('.').filter_map(|part| part.parse().ok()).collect();
        let older = wanted.is_some_and(|wanted| numbers.as_slice() < wanted);
        if major.is_some_and(|major| numbers.first() != Some(&major)) || older {
            rejected.push(format!("{} is Python {version}", slash(&program)));
            continue;
        }
        found = Some(answers);
        break;
    }
    let Some(answers) = found else {
        let wanted_text = match (major, wanted) {
            (_, Some(wanted)) => format!(" {} or newer", wanted.iter().map(u64::to_string).collect::<Vec<_>>().join(".")),
            (Some(major), None) => format!(" {major}"),
            (None, None) => String::new(),
        };
        let mut message = format!(
            "no Python{wanted_text} found: tried {}",
            if tried.is_empty() {
                "nothing (no python on PATH)".to_string()
            } else {
                tried.join(", ")
            }
        );
        for rejection in &rejected {
            message.push_str(&format!("\n  found {rejection}"));
        }
        message.push_str("\nhint: install Python, put it on PATH, or point at its folder with `prefix` or the environment variable Python_ROOT_DIR");
        return Err(message);
    };

    let text = |key: &str| answers[key].as_str().map(String::from).filter(|value| !value.is_empty());
    let executable = PathBuf::from(text("executable").unwrap_or_default());
    search.session.watch(&executable);
    let mut usage = Usage::default();

    // The interpreter
    if targets.iter().any(|target| target.ends_with("::Interpreter")) {
        usage.programs.push(("python".to_string(), executable.clone()));
    }

    // The headers of the development components
    let module = targets
        .iter()
        .any(|target| target.ends_with("::Development") || target.ends_with("::Development.Module") || target.ends_with("::NumPy"));
    let embed = targets
        .iter()
        .any(|target| target.ends_with("::Development") || target.ends_with("::Development.Embed"));
    if !(module || embed) {
        return Ok(usage);
    }
    let include = PathBuf::from(text("include").unwrap_or_default());
    if !search.session.is_file(&include.join("Python.h")) {
        return Err(format!(
            "Python {} ({}) has no Python.h in {}: install its development files (python3-dev, python3-devel)",
            text("version").unwrap_or_default(),
            slash(&executable),
            slash(&include)
        ));
    }
    for folder in [Some(include), text("platinclude").map(PathBuf::from)].into_iter().flatten() {
        if !usage.includes.contains(&folder) && !matches!(slash(&folder).as_str(), "/usr/include" | "/usr/local/include") {
            usage.includes.push(folder);
        }
    }
    if numpy {
        let Some(folder) = text("numpy") else {
            return Err(format!(
                "{} has no NumPy (`import numpy` fails): install it (pip install numpy)",
                slash(&executable)
            ));
        };
        usage.includes.push(PathBuf::from(folder));
    }

    // The library: on Windows modules link it too (its DLL is not copied: beside a program, it would look for Python's
    // own modules there); on macOS modules leave its symbols to the interpreter; on Linux modules link nothing
    let version = text("version").unwrap_or_default();
    let short: String = version.split('.').take(2).collect::<Vec<_>>().join(".");
    if search.os == Os::Windows {
        let base = PathBuf::from(text("base_prefix").unwrap_or_default());
        let suffix = if search.msvc_abi && search.debug { "_d" } else { "" };
        let stem = format!("python{}{suffix}", short.replace('.', ""));
        let library = base.join("libs").join(format!("{stem}.lib"));
        if !search.session.is_file(&library) {
            let why = match suffix {
                "_d" => " (MSVC's debug runtime needs Python's debug library, which pyconfig.h asks for: install Python's debug binaries, or build with a release runtime)",
                _ => "",
            };
            return Err(format!("Python {version} has no {}{why}", slash(&library)));
        }
        usage.libs.push(library);
    } else if embed {
        let library_folder = PathBuf::from(text("libdir").unwrap_or_default());
        let mut candidates = vec![
            library_folder.join(format!("libpython{short}{}.so", text("abiflags").unwrap_or_default())),
            library_folder.join(format!("libpython{short}{}.dylib", text("abiflags").unwrap_or_default())),
        ];
        if let Some(name) = text("ldlibrary") {
            candidates.push(library_folder.join(&name));
            candidates.extend(text("multiarch").map(|multiarch| library_folder.join(multiarch).join(&name)));
        }
        let Some(library) = candidates.into_iter().find(|file| search.session.is_file(file)) else {
            return Err(format!(
                "Python {version} ({}) has no libpython{short} in {}: install its development files (python3-dev, python3-devel)",
                slash(&executable),
                slash(&library_folder)
            ));
        };
        let folder = slash(library.parent().unwrap_or(Path::new("")));
        if !["/usr/lib", "/lib", "/usr/lib64", "/usr/local/lib"]
            .iter()
            .any(|system| folder.starts_with(system))
        {
            usage.link_flags.push(format!("-Wl,-rpath,{folder}"));
        }
        usage.libs.push(library);
    } else if search.os == Os::Macos {
        usage.link_flags.push("-Wl,-undefined,dynamic_lookup".to_string());
    }

    Ok(usage)
}

/// The interpreters to ask, in order: in `prefix` and Python_ROOT_DIR, then on PATH (`python` first on Windows,
/// passing over the Store's stand-ins, then the `py` launcher), as (program, arguments before `-c`).
fn python_candidates(request: &Request, major: Option<u64>, search: &Search) -> Vec<(PathBuf, Vec<String>)> {
    let mut candidates = Vec::new();
    let names: Vec<String> = match major {
        Some(major) => vec![format!("python{major}"), "python".to_string()],
        None => vec!["python3".to_string(), "python".to_string()],
    };

    // The user's folders
    let mut roots: Vec<PathBuf> = request.prefixes.to_vec();
    for variable in ["Python_ROOT_DIR", "Python3_ROOT_DIR", "Python2_ROOT_DIR"] {
        roots.extend(search.session.variable(variable).filter(|value| !value.is_empty()).map(PathBuf::from));
    }
    for root in &roots {
        for folder in [root.clone(), root.join("bin")] {
            for name in &names {
                let file = folder.join(if search.os == Os::Windows { format!("{name}.exe") } else { name.clone() });
                if search.session.is_file(&file) {
                    candidates.push((file, Vec::new()));
                }
            }
        }
    }
    if !roots.is_empty() {
        return candidates;
    }

    // PATH's
    search.session.variable("PATH");
    let path_names: Vec<String> = match cfg!(windows) {
        true => names.iter().rev().cloned().collect(),
        false => names.clone(),
    };
    for name in &path_names {
        if let Some(program) = crate::util::which(name).filter(|program| !slash(program).contains("/WindowsApps/")) {
            candidates.push((program, Vec::new()));
        }
    }
    if cfg!(windows) {
        if let Some(launcher) = crate::util::which("py") {
            let version = format!("-{}", major.unwrap_or(3));
            candidates.push((launcher, vec![version]));
        }
    }

    candidates
}

/// An interpreter's answers to sysconfig's questions (and NumPy's include folder), as JSON.
fn ask_python(program: &Path, arguments: &[String], numpy: bool) -> Option<serde_json::Value> {
    const SCRIPT: &str = "import json, sys, sysconfig\n\
        v = sysconfig.get_config_var\n\
        p = sysconfig.get_paths()\n\
        d = {'executable': sys.executable, 'version': '%d.%d.%d' % tuple(sys.version_info[:3]), 'include': p.get('include'),\n\
        \x20    'platinclude': p.get('platinclude'), 'libdir': v('LIBDIR'), 'ldlibrary': v('LDLIBRARY'), 'multiarch': v('MULTIARCH'),\n\
        \x20    'base_prefix': getattr(sys, 'base_prefix', sys.prefix), 'abiflags': getattr(sys, 'abiflags', '')}\n\
        if 'numpy' in sys.argv:\n\
        \x20   try:\n\
        \x20       import numpy\n\
        \x20       d['numpy'] = numpy.get_include()\n\
        \x20   except Exception:\n\
        \x20       pass\n\
        print(json.dumps(d))\n";

    let mut command = std::process::Command::new(program);
    command.args(arguments).arg("-c").arg(SCRIPT);
    if numpy {
        command.arg("numpy");
    }
    let output = command.output().ok().filter(|output| output.status.success())?;

    serde_json::from_slice(output.stdout.trim_ascii()).ok()
}

/// The DLL an import library loads, in the package's bin folder (`debug/bin` for `debug/lib`) or beside the library.
fn dll_beside(library: &Path, dll: &str, session: &Session) -> Option<PathBuf> {
    let folder = library.parent()?;
    [folder.parent().map(|parent| parent.join("bin")), Some(folder.to_path_buf())]
        .into_iter()
        .flatten()
        .map(|candidate| candidate.join(dll))
        .find(|file| session.is_file(file))
}

/// The DLL an import library loads: MSVC's (`zlib.lib`, short import members) or MinGW's (`libz.dll.a`, whose
/// objects name it). None for a static library or a file that is no archive.
pub(crate) fn import_library_dll(file: &Path) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    let mingw = file.to_string_lossy().to_ascii_lowercase().ends_with(".dll.a");

    for (name, data) in archive_members(&bytes) {
        // The symbol tables and the long names (a member named `/0` has a long name: the DLL's)
        if matches!(name.as_str(), "/" | "//" | "/SYM64/") {
            continue;
        }

        // A short import member: its header, the symbol's name, then the DLL's
        if data.starts_with(&[0, 0, 0xff, 0xff]) && data.len() > 20 {
            let mut strings = data[20..].split(|byte| *byte == 0);
            let _symbol = strings.next()?;
            return strings.next().map(|dll| String::from_utf8_lossy(dll).into_owned());
        }

        // dlltool's objects hold the DLL's name as a string
        if mingw {
            if let Some(dll) = dll_name_in(data) {
                return Some(dll);
            }
        }
    }

    None
}

/// The first `<name>.dll` NUL-terminated string in an object's bytes.
fn dll_name_in(data: &[u8]) -> Option<String> {
    let lower = data.to_ascii_lowercase();
    let end = lower.windows(5).position(|window| window == b".dll\0")? + 4;
    let start = data[..end]
        .iter()
        .rposition(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')))
        .map_or(0, |position| position + 1);

    (end > start + 4).then(|| String::from_utf8_lossy(&data[start..end]).into_owned())
}

/// The compiler a library archive's C++ code was built for, by the names in its symbol table: MSVC's decorated
/// names (`?name@@...`) or the Itanium ABI's of GCC and Clang (`_ZN...`). None for an archive of C functions only,
/// which every compiler links, or a file that is no archive.
pub(crate) fn cxx_abi(file: &Path) -> Option<CxxAbi> {
    use std::io::Read;

    // The first member: the symbol table (a count, the members' offsets, then the names), big-endian in both formats
    let mut archive = std::fs::File::open(file).ok()?;
    let mut header = [0u8; 68];
    archive.read_exact(&mut header).ok()?;
    if &header[..8] != b"!<arch>\n" || header[8..24].trim_ascii() != b"/" {
        return None;
    }
    let size: usize = std::str::from_utf8(&header[56..66]).ok()?.trim().parse().ok()?;
    let mut table = vec![0u8; size];
    archive.read_exact(&mut table).ok()?;
    let count = u32::from_be_bytes(table.get(..4)?.try_into().ok()?) as usize;
    let names = table.get(4 + count * 4..)?;

    names.split(|byte| *byte == 0).find_map(|name| {
        let name = name.strip_prefix(b"__imp_").unwrap_or(name);
        match name {
            [b'?', ..] => Some(CxxAbi::Msvc),
            [b'_', b'Z', ..] | [b'_', b'_', b'Z', ..] => Some(CxxAbi::Gnu),
            _ => None,
        }
    })
}

/// An archive's members: each one's name field and data.
pub(crate) fn archive_members(bytes: &[u8]) -> Vec<(String, &[u8])> {
    let mut members = Vec::new();
    if !bytes.starts_with(b"!<arch>\n") {
        return members;
    }

    let mut offset = 8;
    while offset + 60 <= bytes.len() {
        let header = &bytes[offset..offset + 60];
        let Some(size) = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|size| size.trim().parse::<usize>().ok())
        else {
            break;
        };
        let start = offset + 60;
        let end = (start + size).min(bytes.len());
        members.push((String::from_utf8_lossy(&header[..16]).trim().to_string(), &bytes[start..end]));
        offset = end + (size & 1);
    }

    members
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive of these members (name, data), with a symbol table of `symbols` first.
    fn archive(symbols: &[&str], members: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"!<arch>\n".to_vec();
        let mut add = |name: &str, data: &[u8]| {
            bytes.extend(format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 0, 644, data.len()).as_bytes());
            bytes.extend(data);
            if data.len() % 2 == 1 {
                bytes.push(b'\n');
            }
        };

        let mut table = (symbols.len() as u32).to_be_bytes().to_vec();
        table.extend(std::iter::repeat_n(0u8, symbols.len() * 4));
        for symbol in symbols {
            table.extend(symbol.as_bytes());
            table.push(0);
        }
        add("/", &table);
        for (name, data) in members {
            add(name, data);
        }

        bytes
    }

    #[test]
    fn reads_import_libraries_and_symbol_tables() {
        let folder = std::env::temp_dir().join(format!("anvil-find-module-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();

        // MSVC's short import member: header, symbol, DLL
        let mut short = vec![0, 0, 0xff, 0xff, 0, 0, 0x64, 0x86];
        short.extend([0u8; 12]);
        short.extend(b"deflate\0zlibd1.dll\0");
        let import = folder.join("zlibd.lib");
        std::fs::write(&import, archive(&["__imp_deflate", "deflate"], &[("zlibd1.dll/", short)])).unwrap();
        assert_eq!(import_library_dll(&import).as_deref(), Some("zlibd1.dll"));
        assert_eq!(cxx_abi(&import), None);

        // MinGW's: the DLL's name in an object; a static library is no import library
        let mingw = folder.join("libz.dll.a");
        std::fs::write(
            &mingw,
            archive(&["_ZN2qt6assertEv"], &[("d000001.o/", b"\x4c\x01junk\0libzlib1.dll\0".to_vec())]),
        )
        .unwrap();
        assert_eq!(import_library_dll(&mingw).as_deref(), Some("libzlib1.dll"));
        assert_eq!(cxx_abi(&mingw), Some(CxxAbi::Gnu));
        let static_library = folder.join("png.lib");
        std::fs::write(
            &static_library,
            archive(&["?qt_assert@@YAXPEBD00H@Z"], &[("png.obj/", b"code.dll\0".to_vec())]),
        )
        .unwrap();
        assert_eq!(import_library_dll(&static_library), None);
        assert_eq!(cxx_abi(&static_library), Some(CxxAbi::Msvc));
        assert_eq!(cxx_abi(&folder.join("missing.lib")), None);

        std::fs::remove_dir_all(&folder).ok();
    }

    #[test]
    fn knows_module_only_packages() {
        assert_eq!(module_of_target("SQLite::SQLite3").map(|package| package.name), Some("SQLite3"));
        assert_eq!(module_of_target("python3::python").map(|package| package.name), Some("Python"));
        assert_eq!(module_of_target("OpenSSL::Crypto").map(|package| package.name), Some("OpenSSL"));
        assert!(module_of_target("Threads::Threads").is_none() && module_of_target("fmt::fmt").is_none());
        assert_eq!(module_only_package("openssl").map(|(_, pc, _)| pc), Some(Some("libssl")));
        assert_eq!(module_only_package("PNG").map(|(_, pc, _)| pc), Some(Some("libpng")));
        assert!(module_only_package("fmt").is_none() && module_only_package("Threads").is_none());
        assert!(find_module("ZLIB::ZLIB").is_some() && find_module("fmt::fmt").is_none());
        assert_eq!(find_module("X11::Xrandr").map(|module| module.links), Some(&["X11::X11"][..]));
    }

    #[test]
    fn components_name_targets() {
        let openssl = module_package("openssl").unwrap();
        assert_eq!(openssl.targets(&[]).unwrap(), vec!["OpenSSL::SSL", "OpenSSL::Crypto"]);
        assert_eq!(openssl.targets(&["crypto".into()]).unwrap(), vec!["OpenSSL::Crypto"]);
        let error = openssl.targets(&["SLL".into()]).unwrap_err();
        assert!(
            error.contains("no component `SLL` (did you mean `SSL`?)") && error.contains("SSL, Crypto"),
            "{error}"
        );

        let x11 = module_package("X11").unwrap();
        assert_eq!(x11.targets(&["Xrandr".into()]).unwrap(), vec!["X11::X11", "X11::Xrandr"]);
        assert_eq!(module_package("python3").unwrap().name, "Python");
        assert_eq!(
            module_package("Boost").unwrap().targets(&["filesystem".into()]).unwrap(),
            vec!["Boost::headers", "Boost::filesystem"]
        );
        assert!(module_package("OpenGL").unwrap().targets(&["EGL".into()]).is_ok());
    }

    #[test]
    fn reads_versions_from_headers() {
        let folder = std::env::temp_dir().join(format!("anvil-find-module-version-{}", std::process::id()));
        let write = |relative: &str, text: &str| {
            let file = folder.join(relative);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write("openssl/opensslv.h", "# define OPENSSL_VERSION_TEXT \"OpenSSL 1.1.1w  11 Sep 2023\"\n");
        write(
            "expat.h",
            "#define XML_MAJOR_VERSION 2\n#define XML_MINOR_VERSION 5\n#define XML_MICRO_VERSION 0\n",
        );
        write("boost/version.hpp", "#define BOOST_VERSION 108600\n");
        write("bzlib.h", "   bzip2/libbzip2 version 1.0.8 of 13 July 2019\n");
        let session = Session::default();
        let version = |name: &str| read_version(module_package(name).unwrap(), std::slice::from_ref(&folder), &session);

        assert_eq!(version("OpenSSL").as_deref(), Some("1.1.1"));
        assert_eq!(version("EXPAT").as_deref(), Some("2.5.0"));
        assert_eq!(version("Boost").as_deref(), Some("1.86.0"));
        assert_eq!(version("BZip2").as_deref(), Some("1.0.8"));
        assert_eq!(version("ZLIB"), None);

        std::fs::remove_dir_all(&folder).ok();
    }
}
