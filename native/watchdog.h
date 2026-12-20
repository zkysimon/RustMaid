#pragma once

#include <Python.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <climits>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#else
#include <cerrno>
#include <fcntl.h>
#include <unistd.h>
#if defined(__linux__)
#include <sys/syscall.h>
#endif
#endif

namespace pagermaid_watchdog {

using Clock = std::chrono::steady_clock;
using Millis = std::chrono::milliseconds;
constexpr size_t slot_size = 384;  // Must match _SLOT_SIZE in watchdog.py.
constexpr char capsule_name[] = "_pagermaid_native.Watchdog";

struct PythonError {};

[[noreturn]] inline void exit_current_process() noexcept {
#ifdef _WIN32
    // ExitProcess can deadlock running DLL detach hooks in a frozen app.
    TerminateProcess(GetCurrentProcess(), 0);
    ExitProcess(0);
#else
    _exit(0);
#endif
}

inline long long unix_seconds() noexcept {
    return std::chrono::duration_cast<std::chrono::seconds>(
        std::chrono::system_clock::now().time_since_epoch()).count();
}

#ifdef _WIN32
inline auto process_id() { return GetCurrentProcessId(); }

struct Handle {
    HANDLE value = nullptr;
    Handle() = default;
    Handle(const Handle&) = delete;
    Handle& operator=(const Handle&) = delete;
    ~Handle() { if (value && value != INVALID_HANDLE_VALUE) CloseHandle(value); }

    void duplicate(HANDLE original, DWORD access, DWORD options) {
        if (!DuplicateHandle(GetCurrentProcess(), original, GetCurrentProcess(), &value,
                             access, FALSE, options))
            throw std::runtime_error("could not duplicate a watchdog handle");
    }
};

inline std::wstring wide(PyObject* object) {
    Py_ssize_t length = 0;
    wchar_t* buffer = PyUnicode_AsWideCharString(object, &length);
    if (!buffer) throw PythonError{};
    std::unique_ptr<wchar_t, decltype(&PyMem_Free)> storage(buffer, PyMem_Free);
    std::wstring result(buffer, static_cast<size_t>(length));
    if (result.find(L'\0') != result.npos) throw std::invalid_argument("embedded NUL");
    return result;
}

struct Journal {
    Handle file;
    void open(unsigned long long handle) {
        file.duplicate(reinterpret_cast<HANDLE>(static_cast<uintptr_t>(handle)),
                       0, DUPLICATE_SAME_ACCESS);
    }
    bool write(const char* record) const noexcept {
        if (!file.value) return false;
        DWORD count = 0;
        return WriteFile(file.value, record, slot_size, &count, nullptr) && count == slot_size &&
            FlushFileBuffers(file.value);
    }
};

struct Launch {
    std::wstring cwd, exe, command, writable;
    Handle predecessor;
    Handle streams[3];
    std::array<HANDLE, 4> inherit{};
    std::vector<unsigned char> attributes;
    SIZE_T attribute_size = 0;

    void prepare(PyObject* directory, PyObject* executable, PyObject* arguments) {
        cwd = wide(directory);
        exe = wide(executable);
        predecessor.duplicate(GetCurrentProcess(), SYNCHRONIZE, 0);
        command = wide(arguments) + L" " +
            std::to_wstring(reinterpret_cast<uintptr_t>(predecessor.value));
        if (command.size() >= 32767) throw std::invalid_argument("watchdog command line too long");
        writable = command;
        const DWORD ids[] = {STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE};
        for (size_t i = 0; i < 3; ++i) {
            auto source = GetStdHandle(ids[i]);
            if (source && source != INVALID_HANDLE_VALUE) {
                streams[i].duplicate(source, 0, DUPLICATE_SAME_ACCESS);
            } else {
                streams[i].value = CreateFileW(L"NUL", i ? GENERIC_WRITE : GENERIC_READ,
                    FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_EXISTING, 0, nullptr);
                if (streams[i].value == INVALID_HANDLE_VALUE)
                    throw std::runtime_error("could not open a watchdog standard stream");
            }
            inherit[i] = streams[i].value;
        }
        inherit[3] = predecessor.value;
        InitializeProcThreadAttributeList(nullptr, 1, 0, &attribute_size);
        if (!attribute_size) throw std::runtime_error("watchdog handle list unavailable");
        attributes.resize(attribute_size);
    }

    void replace() noexcept {
        // The gate inherits exactly three standard streams and a synchronize-only
        // handle to THIS process. In particular it cannot inherit session locks,
        // sockets or another process's handle through a permissive child launch.
        auto* list = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(attributes.data());
        if (!InitializeProcThreadAttributeList(list, 1, 0, &attribute_size)) return;
        BOOL ok = TRUE;
        for (auto handle : inherit) {
            if (!SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) ok = FALSE;
        }
        if (ok) ok = UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            inherit.data(), sizeof(inherit), nullptr, nullptr);
        STARTUPINFOEXW startup{};
        startup.StartupInfo.cb = sizeof(startup);
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = inherit[0];
        startup.StartupInfo.hStdOutput = inherit[1];
        startup.StartupInfo.hStdError = inherit[2];
        startup.lpAttributeList = list;
        PROCESS_INFORMATION process{};
        std::copy(command.begin(), command.end(), writable.begin());
        if (ok) ok = CreateProcessW(exe.c_str(), writable.data(), nullptr, nullptr, TRUE,
            EXTENDED_STARTUPINFO_PRESENT, nullptr, cwd.c_str(), &startup.StartupInfo, &process);
        for (auto handle : inherit) SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        DeleteProcThreadAttributeList(list);
        if (ok) {
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
            // Terminate only ourselves, after the wait-gated child exists.
            exit_current_process();
        }
    }
};

#else
inline auto process_id() { return getpid(); }

struct Journal {
    int fd = -1;
    ~Journal() { if (fd >= 0) close(fd); }
    void open(unsigned long long handle) {
        if (handle > static_cast<unsigned long long>(INT_MAX))
            throw std::invalid_argument("invalid watchdog journal descriptor");
        fd = fcntl(static_cast<int>(handle), F_DUPFD_CLOEXEC, 0);
        if (fd < 0) throw std::runtime_error("could not duplicate the watchdog journal");
    }
    bool write(const char* record) const noexcept {
        if (fd < 0) return false;
        size_t offset = 0;
        while (offset < slot_size) {
            auto count = ::write(fd, record + offset, slot_size - offset);
            if (count < 0 && errno == EINTR) continue;
            if (count <= 0) return false;
            offset += static_cast<size_t>(count);
        }
        int result;
        do { result = fsync(fd); } while (result < 0 && errno == EINTR);
        return result == 0;
    }
};

inline std::string filesystem_bytes(PyObject* object) {
    PyObject* bytes = PyUnicode_EncodeFSDefault(object);
    if (!bytes) throw PythonError{};
    std::unique_ptr<PyObject, decltype(&Py_DecRef)> owner(bytes, Py_DecRef);
    std::string result(PyBytes_AsString(bytes), static_cast<size_t>(PyBytes_Size(bytes)));
    if (result.empty() || result.front() != '/' || result.find('\0') != result.npos)
        throw std::invalid_argument("watchdog requires an absolute path");
    return result;
}

struct CStringArray {
    std::vector<std::string> strings;
    std::vector<char*> pointers;

    void prepare(PyObject* tuple) {
        if (!PyTuple_Check(tuple)) throw std::invalid_argument("expected a tuple of OS strings");
        auto count = PyTuple_Size(tuple);
        strings.reserve(static_cast<size_t>(count));
        for (Py_ssize_t i = 0; i < count; ++i) {
            char* data = nullptr;
            Py_ssize_t length = 0;
            if (PyBytes_AsStringAndSize(PyTuple_GetItem(tuple, i), &data, &length) < 0)
                throw PythonError{};
            if (std::memchr(data, 0, static_cast<size_t>(length)))
                throw std::invalid_argument("embedded NUL in watchdog OS string");
            strings.emplace_back(data, static_cast<size_t>(length));
        }
        for (auto& value : strings) pointers.push_back(value.data());
        pointers.push_back(nullptr);
    }
};

struct Launch {
    std::string cwd, exe;
    CStringArray argv, env;
    void prepare(PyObject* directory, PyObject* executable, PyObject* arguments) {
        cwd = filesystem_bytes(directory);
        exe = filesystem_bytes(executable);
        if (!PyTuple_Check(arguments) || PyTuple_Size(arguments) != 2)
            throw std::invalid_argument("expected a watchdog argv and environment");
        argv.prepare(PyTuple_GetItem(arguments, 0));
        env.prepare(PyTuple_GetItem(arguments, 1));
        if (argv.strings.empty() || argv.strings.front() != exe)
            throw std::invalid_argument("watchdog argv must start with the selected interpreter");
    }
    void replace() const noexcept {
        // No fork, shell, access to Python, or allocation in the frozen process.
        // Exec replaces every old thread and preserves the service manager's PID.
        if (chdir(cwd.c_str()) != 0) return;
        // SDKs and plugins can deliberately make an account lock or socket
        // inheritable. A fresh service may inherit only its three stdio streams.
#if defined(__linux__) && defined(SYS_close_range)
        // Linux UAPI: CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC. A private
        // table also excludes FDs opened concurrently by other threads.
        if (syscall(SYS_close_range, 3U, ~0U, (1U << 1) | (1U << 2)) != 0)
#endif
        {
            const long limit = sysconf(_SC_OPEN_MAX);
            for (long fd = 3; fd < limit && fd <= INT_MAX; ++fd)
                fcntl(static_cast<int>(fd), F_SETFD, FD_CLOEXEC);
        }
        execve(exe.c_str(), argv.pointers.data(), env.pointers.data());
    }
};
#endif

// Explicitly scoped to the one standalone service's stop. A forked child
// never inherits authority to end or suppress recovery in its parent.
inline std::atomic<decltype(process_id())> shutdown_owner{0};

struct Label {
    char name[65]{};
    char digest[65]{};
};

struct State {
    const decltype(process_id()) owner = process_id();
    Launch launch;
    Journal journal;
    long long timeout_ms = 0, previous_time = 0;
    unsigned long long sequence = 0;
    int previous_delay = 0;
    std::mutex mutex;
    std::condition_variable wake;
    Clock::time_point beat = Clock::now();
    Label label;
    Clock::time_point label_since = beat;
    const char* request = nullptr;
    bool stopped = false;
    std::thread thread;

    ~State() { stop(); }

    void cancel() {
        {
            std::lock_guard<std::mutex> lock(mutex);
            stopped = true;
        }
        wake.notify_one();
    }

    void stop() {
        cancel();
        if (thread.joinable()) thread.join();
    }

    // An independent guard remains live through SDK close and the outer
    // runner's final task drain. Its only terminal action is a clean self-exit.
    // It never opens a journal, prepares a launch or needs the interpreter.
    void exit_at(Clock::time_point deadline) noexcept {
        std::unique_lock<std::mutex> lock(mutex);
        if (!wake.wait_until(lock, deadline, [&] { return stopped; }))
            exit_current_process();
    }

    int backoff(long long now) const noexcept {
        if (previous_time == 0 || now - previous_time >= 900) return 0;
        return std::min(120, std::max(2, previous_delay * 2));
    }

    bool record(const Label& active, const char* reason, int delay, long long stalled_ms) const noexcept {
        char line[slot_size]{};
        const int used = std::snprintf(line, sizeof(line),
            "{\"seq\":%llu,\"time\":%lld,\"reason\":\"%s\",\"timeout_ms\":%lld,"
            "\"stalled_ms\":%lld,\"backoff_seconds\":%d,\"plugin\":\"%s\",\"sha256\":\"%s\",\"commit\":%llu}",
            sequence, unix_seconds(), reason, timeout_ms, stalled_ms, delay, active.name,
            active.digest, sequence);
        if (used < 0 || static_cast<size_t>(used) >= sizeof(line)) return false;
        std::memset(line + used, ' ', sizeof(line) - static_cast<size_t>(used));
        line[sizeof(line) - 1] = '\n';
        return journal.write(line);
    }

    void run() noexcept {
        const Millis step(timeout_ms ? std::clamp(timeout_ms / 4, 1LL, 1000LL) : 1000);
        std::unique_lock<std::mutex> lock(mutex);
        auto sampled = Clock::now(), due = sampled;
        auto observed_beat = beat, observed_label = label_since;
        Clock::duration missing{}, executing{};
        bool pending = false, explicit_restart = false, gave_grace = false;
        int delay = 0;
        while (!stopped && shutdown_owner.load() != owner) {
            auto now = Clock::now();
            const bool requested = request != nullptr;
            const auto gap = now - sampled;
            // Count only time corroborated by successive native observations.
            // A shared suspend or CPU pause can contribute at most one sample.
            // Even on a host with coarse timers a truly stuck loop will
            // accumulate misses while this thread keeps getting scheduled.
            auto credit = std::min(gap, Clock::duration(step));
            if (beat != observed_beat) {
                missing = std::min(credit, now - beat);
                observed_beat = beat;
                if (!requested) pending = false;
            } else {
                missing += credit;
            }
            executing = label_since == observed_label ? executing + credit :
                std::min(credit, now - label_since);
            observed_label = label_since;
            sampled = now;
            bool overdue = timeout_ms && missing >= Millis(timeout_ms);
            if (!overdue && !requested) {
                pending = false;
            } else if (!pending || explicit_restart != requested) {
                pending = true;
                explicit_restart = requested;
                gave_grace = false;
                delay = backoff(unix_seconds());
                due = now + std::max(Millis(delay * 1000), requested ? Millis(0) : step);
            }
            if (pending && !requested && now >= due && gap > 2 * step && !gave_grace) {
                // We woke late at the handover deadline. Give the loop another
                // scheduling opportunity before acting on this same missed beat.
                gave_grace = true;
                due = now + step;
            }
            if (pending && now >= due) {
                // A flood of short slices can also starve timers. Attribute only
                // one uninterrupted slice that itself crossed the hard deadline.
                auto active = !requested && executing >= Millis(timeout_ms) ? label : Label{};
                auto age = std::chrono::duration_cast<Millis>(now - beat).count();
                const char* reason = requested ? request : "event_loop_stalled";
                lock.unlock();
                if (shutdown_owner.load() == owner) return;
                bool recorded = record(active, reason, delay, age);
                lock.lock();
                if (!recorded) {
                    // Even a full/broken journal cannot cause a tight crash loop.
                    wake.wait_for(lock, std::chrono::seconds(30), [&] { return stopped; });
                }
                // A transient launch failure (e.g. during an update) must also
                // recover standalone. A stop can cancel before a launch/retry.
                while (!stopped && shutdown_owner.load() != owner) {
                    launch.replace();
                    wake.wait_for(lock, std::chrono::seconds(30), [&] { return stopped; });
                }
                return;
            }
            wake.wait_for(lock, step, [&] { return stopped || (request != nullptr) != requested; });
        }
    }
};

inline State* get(PyObject* capsule) {
    return static_cast<State*>(PyCapsule_GetPointer(capsule, capsule_name));
}

inline void destroy(PyObject* capsule) {
    auto* state = get(capsule);
    // A forked plugin child inherited memory but no watchdog thread. Never
    // acquire a mutex that may have been owned by a vanished parent thread.
    if (state && state->owner == process_id()) delete state;
}

inline PyObject* publish(std::unique_ptr<State> state) {
    auto* capsule = PyCapsule_New(state.get(), capsule_name, destroy);
    if (capsule) state.release();
    return capsule;
}

inline PyObject* arm(PyObject*, PyObject* args) {
    long long timeout, previous_time;
    unsigned long long seq;
    int previous_delay;
    PyObject *cwd, *exe, *command, *handle;
    if (!PyArg_ParseTuple(args, "LUUOOKLi:watchdog_arm", &timeout, &cwd, &exe, &command,
                          &handle, &seq, &previous_time, &previous_delay)) return nullptr;
    try {
        if (timeout < 0 || timeout > 9223372036854LL || previous_time < 0 ||
            previous_delay < 0 || previous_delay > 120 || !seq)
            throw std::invalid_argument("invalid watchdog parameters");
        auto state = std::make_unique<State>();
        state->timeout_ms = timeout;
        state->sequence = seq;
        state->previous_time = previous_time;
        state->previous_delay = previous_delay;
        state->launch.prepare(cwd, exe, command);
        if (handle != Py_None) {
            auto number = PyLong_AsUnsignedLongLong(handle);
            if (PyErr_Occurred()) return nullptr;
            state->journal.open(number);
        }
        state->beat = Clock::now();
        state->thread = std::thread(&State::run, state.get());
        return publish(std::move(state));
    } catch (const PythonError&) {
        return nullptr;
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    } catch (const std::exception& error) {
        PyErr_SetString(PyExc_RuntimeError, error.what());
        return nullptr;
    }
}

inline PyObject* begin_shutdown(PyObject*, PyObject* args) {
    long long timeout_ms;
    PyObject* recovery;
    if (!PyArg_ParseTuple(args, "LO:watchdog_begin_shutdown", &timeout_ms, &recovery)) return nullptr;
    if (timeout_ms < 0 || timeout_ms > 9223372036854LL) {
        PyErr_SetString(PyExc_ValueError, "invalid shutdown timeout");
        return nullptr;
    }
    try {
        const auto now = Clock::now();
        const auto remaining = std::chrono::duration_cast<Millis>(Clock::time_point::max() - now);
        const auto deadline = timeout_ms >= remaining.count() ? Clock::time_point::max() :
            now + Millis(timeout_ms);
        State* previous = nullptr;
        if (recovery != Py_None) {
            previous = get(recovery);
            if (!previous) return nullptr;
        }
        shutdown_owner.store(process_id());
        std::unique_ptr<State> guard;
        if (timeout_ms) {
            guard = std::make_unique<State>();
            guard->thread = std::thread(&State::exit_at, guard.get(), deadline);
        }
        // The exit-only timer is running before we wait on any recovery
        // worker lock. Python disarm() joins that cancelled worker.
        if (previous && previous->owner == process_id()) previous->cancel();
        if (!guard) Py_RETURN_NONE;
        return publish(std::move(guard));
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    } catch (const std::exception& error) {
        PyErr_SetString(PyExc_RuntimeError, error.what());
        return nullptr;
    }
}

inline PyObject* pulse(PyObject*, PyObject* capsule) {
    State* state = get(capsule);
    if (!state) return nullptr;
    if (state->owner == process_id()) {
        std::lock_guard<std::mutex> lock(state->mutex);
        state->beat = Clock::now();
    }
    Py_RETURN_NONE;
}

inline PyObject* set_label(PyObject*, PyObject* args) {
    PyObject* capsule;
    const char *name, *digest;
    Py_ssize_t size, digest_size;
    if (!PyArg_ParseTuple(args, "Os#s#:watchdog_label", &capsule, &name, &size, &digest, &digest_size))
        return nullptr;
    State* state = get(capsule);
    if (!state) return nullptr;
    Label active{};
    // The Python wrapper supplies UTF-8 identifiers collected by the plugin
    // loader. Also enforce a fixed bound and JSON-safe characters at the ABI.
    auto safe = [](unsigned char c) {
        return c >= 128 || (c >= '0' && c <= '9') || (c >= 'A' && c <= 'Z') ||
            (c >= 'a' && c <= 'z') || c == '_' || c == '-';
    };
    if (size <= 64 && std::all_of(name, name + size, safe)) {
        std::memcpy(active.name, name, static_cast<size_t>(size));
        if (digest_size == 64 && std::all_of(digest, digest + 64, [](char c) {
                return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
            })) std::memcpy(active.digest, digest, 64);
    }
    if (state->owner == process_id()) {
        std::lock_guard<std::mutex> lock(state->mutex);
        state->label = active;
        state->label_since = Clock::now();
    }
    Py_RETURN_NONE;
}

inline PyObject* restart(PyObject*, PyObject* args) {
    PyObject* capsule;
    const char* reason;
    Py_ssize_t length;
    if (!PyArg_ParseTuple(args, "Os#:watchdog_restart", &capsule, &reason, &length)) return nullptr;
    State* state = get(capsule);
    if (!state) return nullptr;
    if (state->owner == process_id()) {
        {
            std::lock_guard<std::mutex> lock(state->mutex);
            if (!state->request) {
                // Only stable application codes may appear in a diagnostic.
                state->request = "sdk_stalled";
                for (const char* code : {"telegram_connect_incomplete", "telegram_dispatch_workers_stalled",
                         "telegram_primary_state_inconsistent", "telegram_probe_cancellation_stalled",
                         "telegram_reconnect_cancellation_stalled", "telegram_session_connect_stalled",
                         "telegram_session_stop_stalled"}) {
                    if (static_cast<size_t>(length) == std::strlen(code) &&
                        std::memcmp(reason, code, static_cast<size_t>(length)) == 0) {
                        state->request = code;
                        break;
                    }
                }
            }
        }
        state->wake.notify_one();
    }
    Py_RETURN_NONE;
}

inline PyObject* disarm(PyObject*, PyObject* capsule) {
    State* state = get(capsule);
    if (!state) return nullptr;
    if (state->owner == process_id()) state->stop();
    Py_RETURN_NONE;
}

inline PyObject* finish_shutdown(PyObject*, PyObject* capsule) {
    if (capsule != Py_None) {
        State* guard = get(capsule);
        if (!guard) return nullptr;
        if (guard->owner == process_id()) guard->stop();
    }
    auto owner = process_id();
    shutdown_owner.compare_exchange_strong(owner, 0);
    Py_RETURN_NONE;
}

} // namespace pagermaid_watchdog

inline int add_watchdog_functions(PyObject* module) {
    using namespace pagermaid_watchdog;
    static PyMethodDef functions[] = {
        {"watchdog_arm", arm, METH_VARARGS, "Arm a native service watchdog."},
        {"watchdog_pulse", pulse, METH_O, "Record event-loop progress."},
        {"watchdog_label", set_label, METH_VARARGS, "Mark the active external plugin."},
        {"watchdog_restart", restart, METH_VARARGS, "Request handover after a confirmed SDK stall."},
        {"watchdog_disarm", disarm, METH_O, "Stop the watchdog and join its native thread."},
        {"watchdog_begin_shutdown", begin_shutdown, METH_VARARGS, "Begin an exit-only service deadline."},
        {"watchdog_finish_shutdown", finish_shutdown, METH_O, "Cancel and join the exit-only deadline."},
        {nullptr, nullptr, 0, nullptr}
    };
    return PyModule_AddFunctions(module, functions);
}
