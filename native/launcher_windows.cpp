// Load the selected interpreter into this process. CPython uses the venv's
// python.exe as sys.executable for site discovery, pip, and application restarts.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <Python.h>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <stdexcept>
#include <string>
#include <vector>

namespace fs = std::filesystem;

static fs::path executable_path() {
    std::vector<wchar_t> path(MAX_PATH);
    for (;;) {
        const DWORD length = GetModuleFileNameW(nullptr, path.data(), static_cast<DWORD>(path.size()));
        if (!length) throw std::runtime_error("could not locate the launcher");
        if (length < path.size()) return std::wstring(path.data(), length);
        path.resize(path.size() * 2);
    }
}

static fs::path interpreter(const fs::path& root) {
    if (const auto* value = _wgetenv(L"PAGERMAID_PYTHON"); value && *value)
        return fs::absolute(value);
    if (const auto* value = _wgetenv(L"VIRTUAL_ENV"); value && *value)
        return fs::absolute(fs::path(value) / L"Scripts/python.exe");
    for (const wchar_t* dir : {L".venv", L"venv"}) {
        auto local = root / dir / L"Scripts/python.exe";
        if (fs::is_regular_file(local)) return local;
    }

    const auto* value = _wgetenv(L"PATH");
    const std::wstring paths(value ? value : L"");
    for (size_t start = 0; start < paths.size();) {
        const auto end = paths.find(L';', start);
        auto dir = paths.substr(start, end - start);
        if (dir.size() >= 2 && dir.front() == L'"' && dir.back() == L'"')
            dir = dir.substr(1, dir.size() - 2);
        auto candidate = fs::path(dir) / L"python.exe";
        if (!dir.empty() && fs::is_regular_file(candidate)) return fs::absolute(candidate);
        if (end == std::wstring::npos) break;
        start = end + 1;
    }
    throw std::runtime_error("set PAGERMAID_PYTHON to the full path of python.exe");
}

static fs::path python_dll(const fs::path& python) {
    auto dir = python.parent_path();
    auto dll = dir / PAGERMAID_PYTHON_DLL;
    if (fs::is_regular_file(dll)) return dll;
    // The standard Windows venv redirector keeps its base Python in pyvenv.cfg.
    std::ifstream config(dir.parent_path() / L"pyvenv.cfg");
    std::string line;
    while (std::getline(config, line)) {
        auto equals = line.find('=');
        if (equals == std::string::npos) continue;
        auto key = line.substr(0, equals);
        key.erase(key.find_last_not_of(" \t") + 1);
        if (key != "home") continue;
        auto begin = line.find_first_not_of(" \t", equals + 1);
        if (begin == std::string::npos) break;
        auto end = line.find_last_not_of(" \t\r");
        return fs::u8path(line.substr(begin, end - begin + 1)) / PAGERMAID_PYTHON_DLL;
    }
    return dll;
}

template<typename Function>
static Function symbol(HMODULE module, const char* name) {
    const auto address = GetProcAddress(module, name);
    if (!address) throw std::runtime_error(std::string("missing CPython symbol ") + name);
    return reinterpret_cast<Function>(address);
}

int wmain(int argc, wchar_t** argv) {
    try {
        auto root = executable_path().parent_path().parent_path();
        auto python = interpreter(root);
        if (!fs::is_regular_file(python)) {
            std::wcerr << L"PagerMaid could not find the interpreter " << python << L'\n';
            return 1;
        }
        auto dll = python_dll(python);
        auto library = LoadLibraryExW(dll.c_str(), nullptr,
                                      LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
        if (!library) {
            auto error = GetLastError();
            std::wcerr << L"PagerMaid could not load " << dll << L" (Windows error " << error
                       << L"). Select the matching CPython with PAGERMAID_PYTHON.\n";
            return 1;
        }
        fs::current_path(root);
        auto init = symbol<decltype(&PyConfig_InitPythonConfig)>(library, "PyConfig_InitPythonConfig");
        auto set_string = symbol<decltype(&PyConfig_SetString)>(library, "PyConfig_SetString");
        auto set_argv = symbol<decltype(&PyConfig_SetArgv)>(library, "PyConfig_SetArgv");
        auto initialize = symbol<decltype(&Py_InitializeFromConfig)>(library, "Py_InitializeFromConfig");
        auto clear = symbol<decltype(&PyConfig_Clear)>(library, "PyConfig_Clear");
        auto exception = symbol<decltype(&PyStatus_Exception)>(library, "PyStatus_Exception");
        auto exit_status = symbol<decltype(&Py_ExitStatusException)>(library, "Py_ExitStatusException");
        auto run = symbol<decltype(&Py_RunMain)>(library, "Py_RunMain");

        std::wstring path = python.wstring();
        wchar_t module_flag[] = L"-m";
        wchar_t module[] = L"pagermaid";
        std::vector<wchar_t*> args{path.data(), module_flag, module};
        args.insert(args.end(), argv + 1, argv + argc);
        PyConfig config;
        init(&config);
        auto check = [&](PyStatus status) {
            if (exception(status)) {
                clear(&config);
                exit_status(status);
            }
        };
        check(set_string(&config, &config.program_name, path.c_str()));
        check(set_string(&config, &config.executable, path.c_str()));
        // CPython's normal venv redirector also identifies the base interpreter.
        // This matters when the running application creates another venv.
        auto base_python = dll.parent_path() / python.filename();
        check(set_string(&config, &config.base_executable, base_python.c_str()));
        check(set_argv(&config, static_cast<Py_ssize_t>(args.size()), args.data()));
        check(initialize(&config));
        clear(&config);
        return run();
    } catch (const std::exception& error) {
        std::cerr << "PagerMaid launcher: " << error.what() << '\n';
        return 1;
    }
}
