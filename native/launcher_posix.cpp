// Replace this process with the deployment's CPython interpreter.
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <string>
#include <vector>
#include <unistd.h>

#if defined(__APPLE__)
#include <mach-o/dyld.h>
#endif

namespace fs = std::filesystem;

static fs::path find_on_path(const std::string& name) {
    const char* value = std::getenv("PATH");
    if (!value) return {};
    const std::string paths(value);
    for (size_t start = 0; start <= paths.size();) {
        const auto end = paths.find(':', start);
        auto candidate = fs::path(paths.substr(start, end - start)) / name;
        if (fs::is_regular_file(candidate) && access(candidate.c_str(), X_OK) == 0)
            return fs::absolute(candidate);
        if (end == std::string::npos) break;
        start = end + 1;
    }
    return {};
}

static fs::path executable_path(const char* argv0) {
#if defined(__linux__)
    return fs::canonical("/proc/self/exe");
#elif defined(__APPLE__)
    uint32_t size = 0;
    _NSGetExecutablePath(nullptr, &size);
    std::vector<char> path(size);
    if (_NSGetExecutablePath(path.data(), &size) == 0) return fs::canonical(path.data());
#endif
    return fs::canonical(std::strchr(argv0, '/') ? fs::path(argv0) : find_on_path(argv0));
}

static fs::path interpreter(const fs::path& root) {
    if (const char* value = std::getenv("PAGERMAID_PYTHON"); value && *value)
        return fs::absolute(value);  // Preserve venv symlinks.
    if (const char* value = std::getenv("VIRTUAL_ENV"); value && *value)
        return fs::absolute(fs::path(value) / "bin/python");
    for (const char* dir : {".venv", "venv"}) {
        auto local = root / dir / "bin/python";
        if (fs::exists(local)) return local;
    }
    return find_on_path(PAGERMAID_PYTHON_NAME);
}

int main(int argc, char** argv) {
    try {
        auto root = executable_path(argv[0]).parent_path().parent_path();
        auto python = interpreter(root);
        if (python.empty()) {
            std::fprintf(stderr, "PagerMaid requires %s. Set PAGERMAID_PYTHON to its executable.\n",
                         PAGERMAID_PYTHON_NAME);
            return 1;
        }
        fs::current_path(root);
        std::string path = python.string();
        char module_flag[] = "-m";
        char module[] = "pagermaid";
        std::vector<char*> args{path.data(), module_flag, module};
        args.insert(args.end(), argv + 1, argv + argc);
        args.push_back(nullptr);
        execv(path.c_str(), args.data());
        std::fprintf(stderr, "PagerMaid could not run %s: %s\n", path.c_str(), std::strerror(errno));
    } catch (const std::exception& error) {
        std::fprintf(stderr, "PagerMaid launcher: %s\n", error.what());
    }
    return 1;
}
