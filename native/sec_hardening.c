/*
 * Native C11 OS security hardening & fast byte-scanning primitives for original-agent.
 *
 * Provides direct OS security primitives across Windows, Linux, and macOS:
 * - Process hardening (disable core dumps / ptrace memory inspection / WER crash popups)
 * - Guaranteed memory zeroization and constant-time comparison
 * - OS CSPRNG random byte generation (BCryptGenRandom / arc4random_buf / getrandom)
 * - Windows DPAPI user-bound credential encryption at rest
 * - Windows owner-only protected DACL file/directory restriction
 * - Unix process-group SIGKILL for reliable shell timeout cleanup
 * - Fast SIMD-assisted literal substring scanning and binary detection
 */

#if !defined(_WIN32)
#  if !defined(_GNU_SOURCE)
#    define _GNU_SOURCE
#  endif
#endif

#include <stddef.h>
#include <stdint.h>
#include <string.h>

#if defined(_WIN32)
#  define WIN32_LEAN_AND_MEAN
#  include <windows.h>
#  include <wincrypt.h>
#  include <bcrypt.h>
#  include <aclapi.h>
#  include <sddl.h>
#  include <stdio.h>
#else
#  include <errno.h>
#  include <fcntl.h>
#  include <signal.h>
#  include <stdlib.h>
#  include <sys/resource.h>
#  include <sys/types.h>
#  include <unistd.h>
#  if defined(__linux__)
#    include <sys/prctl.h>
#    include <sys/random.h>
#  endif
#endif

void orig_harden_process(void) {
#if defined(_WIN32)
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
#else
    struct rlimit rl;
    rl.rlim_cur = 0;
    rl.rlim_max = 0;
    (void)setrlimit(RLIMIT_CORE, &rl);
#  if defined(__linux__) && defined(PR_SET_DUMPABLE)
    (void)prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);
#  endif
#endif
}

void orig_secure_zero(void *ptr, size_t len) {
    if (ptr == NULL || len == 0) {
        return;
    }
#if defined(_WIN32)
    SecureZeroMemory(ptr, len);
#else
    volatile unsigned char *p = (volatile unsigned char *)ptr;
    while (len-- > 0) {
        *p++ = 0;
    }
#  if defined(__GNUC__) || defined(__clang__)
    __asm__ __volatile__("" : : "r"(ptr) : "memory");
#  endif
#endif
}

int orig_ct_eq(const uint8_t *a, size_t a_len, const uint8_t *b, size_t b_len) {
    if (a_len != b_len) {
        return 0;
    }
    if (a_len == 0) {
        return 1;
    }
    if (a == NULL || b == NULL) {
        return 0;
    }
    volatile uint8_t diff = 0;
    for (size_t i = 0; i < a_len; i++) {
        diff |= (uint8_t)(a[i] ^ b[i]);
    }
    return diff == 0 ? 1 : 0;
}

int orig_csprng_bytes(uint8_t *out, size_t len) {
    if (len == 0) {
        return 0;
    }
    if (out == NULL) {
        return -1;
    }
#if defined(_WIN32)
    size_t offset = 0;
    while (offset < len) {
        size_t remain = len - offset;
        ULONG chunk = remain > 0x7fffffffUL ? 0x7fffffffUL : (ULONG)remain;
        NTSTATUS st = BCryptGenRandom(
            NULL,
            (PUCHAR)(out + offset),
            chunk,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG
        );
        if (st < 0) {
            return -1;
        }
        offset += (size_t)chunk;
    }
    return 0;
#elif defined(__APPLE__)
    arc4random_buf(out, len);
    return 0;
#else
    size_t offset = 0;
#  if defined(__linux__)
    while (offset < len) {
        ssize_t n = getrandom(out + offset, len - offset, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == ENOSYS) {
                break;
            }
            return -1;
        }
        offset += (size_t)n;
    }
    if (offset == len) {
        return 0;
    }
#  endif
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return -1;
    }
    while (offset < len) {
        ssize_t n = read(fd, out + offset, len - offset);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(fd);
            return -1;
        }
        if (n == 0) {
            close(fd);
            return -1;
        }
        offset += (size_t)n;
    }
    close(fd);
    return 0;
#endif
}

int orig_dpapi_protect(
    const uint8_t *plain,
    size_t plain_len,
    uint8_t **out_buf,
    size_t *out_len
) {
#if defined(_WIN32)
    if (out_buf == NULL || out_len == NULL) {
        return -1;
    }
    *out_buf = NULL;
    *out_len = 0;
    if ((plain == NULL && plain_len > 0) || plain_len > 0x7fffffffUL) {
        return -1;
    }
    DATA_BLOB in_blob;
    in_blob.cbData = (DWORD)plain_len;
    in_blob.pbData = (BYTE *)plain;

    DATA_BLOB out_blob;
    out_blob.cbData = 0;
    out_blob.pbData = NULL;

    if (!CryptProtectData(
            &in_blob,
            L"original-agent-secret",
            NULL,
            NULL,
            NULL,
            CRYPTPROTECT_UI_FORBIDDEN,
            &out_blob)) {
        return -1;
    }
    *out_buf = (uint8_t *)out_blob.pbData;
    *out_len = (size_t)out_blob.cbData;
    return 0;
#else
    (void)plain;
    (void)plain_len;
    (void)out_buf;
    (void)out_len;
    return -1;
#endif
}

int orig_dpapi_unprotect(
    const uint8_t *cipher,
    size_t cipher_len,
    uint8_t **out_buf,
    size_t *out_len
) {
#if defined(_WIN32)
    if (out_buf == NULL || out_len == NULL) {
        return -1;
    }
    *out_buf = NULL;
    *out_len = 0;
    if (cipher == NULL || cipher_len == 0 || cipher_len > 0x7fffffffUL) {
        return -1;
    }
    DATA_BLOB in_blob;
    in_blob.cbData = (DWORD)cipher_len;
    in_blob.pbData = (BYTE *)cipher;

    DATA_BLOB out_blob;
    out_blob.cbData = 0;
    out_blob.pbData = NULL;

    if (!CryptUnprotectData(
            &in_blob,
            NULL,
            NULL,
            NULL,
            NULL,
            CRYPTPROTECT_UI_FORBIDDEN,
            &out_blob)) {
        return -1;
    }
    *out_buf = (uint8_t *)out_blob.pbData;
    *out_len = (size_t)out_blob.cbData;
    return 0;
#else
    (void)cipher;
    (void)cipher_len;
    (void)out_buf;
    (void)out_len;
    return -1;
#endif
}

void orig_dpapi_free(uint8_t *buf, size_t len) {
#if defined(_WIN32)
    if (buf != NULL) {
        orig_secure_zero(buf, len);
        LocalFree((HLOCAL)buf);
    }
#else
    (void)buf;
    (void)len;
#endif
}

int orig_restrict_path_owner_only(const uint16_t *wide_path, int is_dir) {
#if defined(_WIN32)
    if (wide_path == NULL || wide_path[0] == 0) {
        return -1;
    }
    HANDLE token = NULL;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) {
        return -1;
    }

    DWORD needed = 0;
    (void)GetTokenInformation(token, TokenUser, NULL, 0, &needed);
    if (needed == 0) {
        CloseHandle(token);
        return -1;
    }
    PTOKEN_USER token_user = (PTOKEN_USER)LocalAlloc(LPTR, needed);
    if (token_user == NULL) {
        CloseHandle(token);
        return -1;
    }
    if (!GetTokenInformation(token, TokenUser, token_user, needed, &needed)) {
        LocalFree(token_user);
        CloseHandle(token);
        return -1;
    }
    CloseHandle(token);

    LPWSTR sid_str = NULL;
    if (!ConvertSidToStringSidW(token_user->User.Sid, &sid_str)) {
        LocalFree(token_user);
        return -1;
    }
    LocalFree(token_user);

    WCHAR sddl[512];
    int written = _snwprintf_s(
        sddl,
        512,
        _TRUNCATE,
        is_dir ? L"D:P(A;OICI;FA;;;%ls)(A;OICI;FA;;;SY)" : L"D:P(A;;FA;;;%ls)(A;;FA;;;SY)",
        sid_str
    );
    LocalFree(sid_str);
    if (written <= 0) {
        return -1;
    }

    PSECURITY_DESCRIPTOR sd = NULL;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl, SDDL_REVISION_1, &sd, NULL)) {
        return -1;
    }

    BOOL dacl_present = FALSE;
    BOOL dacl_defaulted = FALSE;
    PACL dacl = NULL;
    int rc = -1;
    if (GetSecurityDescriptorDacl(sd, &dacl_present, &dacl, &dacl_defaulted) && dacl_present) {
        DWORD err = SetNamedSecurityInfoW(
            (LPWSTR)wide_path,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            NULL,
            NULL,
            dacl,
            NULL
        );
        rc = (err == ERROR_SUCCESS) ? 0 : (int)err;
    }
    LocalFree(sd);
    return rc;
#else
    (void)wide_path;
    (void)is_dir;
    return 0;
#endif
}

int orig_kill_process_group(int32_t pid) {
#if !defined(_WIN32)
    /* Refuse pid <= 1 to prevent signalling our own group or all user processes. */
    if (pid <= 1) {
        return -1;
    }
    return kill(-(pid_t)pid, SIGKILL);
#else
    (void)pid;
    return -1;
#endif
}

int orig_is_binary_bytes(const uint8_t *buf, size_t len) {
    if (buf == NULL || len == 0) {
        return 0;
    }
    size_t check = len < 8192 ? len : 8192;
    return memchr(buf, 0, check) != NULL ? 1 : 0;
}

size_t orig_memmem_fast(
    const uint8_t *haystack,
    size_t hay_len,
    const uint8_t *needle,
    size_t needle_len
) {
    if (needle_len == 0) {
        return 0;
    }
    if (haystack == NULL || needle == NULL || needle_len > hay_len) {
        return (size_t)-1;
    }
    uint8_t first = needle[0];
    if (needle_len == 1) {
        const uint8_t *p = (const uint8_t *)memchr(haystack, first, hay_len);
        return p != NULL ? (size_t)(p - haystack) : (size_t)-1;
    }
    uint8_t last = needle[needle_len - 1];
    size_t limit = hay_len - needle_len + 1;
    const uint8_t *cur = haystack;
    const uint8_t *end = haystack + limit;

    while (cur < end) {
        const uint8_t *hit = (const uint8_t *)memchr(cur, first, (size_t)(end - cur));
        if (hit == NULL) {
            return (size_t)-1;
        }
        if (hit[needle_len - 1] == last) {
            if (needle_len == 2 || memcmp(hit + 1, needle + 1, needle_len - 2) == 0) {
                return (size_t)(hit - haystack);
            }
        }
        cur = hit + 1;
    }
    return (size_t)-1;
}
