#include <winfsp/winfsp.h>
#include <sddl.h>
#include <wchar.h>
#include <stdlib.h>

typedef struct {
    void *volume;
    PSECURITY_DESCRIPTOR security;
    WCHAR label[32];
} MountData;

extern NTSTATUS yad_lookup(void *, PCWSTR, UINT32 *);
extern NTSTATUS yad_open(void *, PCWSTR, BOOLEAN, UINT32, void **, FSP_FSCTL_FILE_INFO *);
extern NTSTATUS yad_info(void *, void *, FSP_FSCTL_FILE_INFO *);
extern NTSTATUS yad_read(void *, void *, void *, UINT64, ULONG, ULONG *);
extern NTSTATUS yad_write(void *, void *, const void *, UINT64, ULONG, BOOLEAN, BOOLEAN, ULONG *, FSP_FSCTL_FILE_INFO *);
extern NTSTATUS yad_resize(void *, void *, UINT64, BOOLEAN, FSP_FSCTL_FILE_INFO *);
extern NTSTATUS yad_flush(void *, void *, FSP_FSCTL_FILE_INFO *);
extern NTSTATUS yad_can_delete(void *, void *);
extern NTSTATUS yad_remove(void *, void *);
extern NTSTATUS yad_rename(void *, void *, PCWSTR, BOOLEAN);
extern void yad_close(void *, void *);
extern NTSTATUS yad_directory(void *, void *, PCWSTR, void *, ULONG);
extern NTSTATUS yad_find_entry(void *, void *, PCWSTR, FSP_FSCTL_FILE_INFO *, PWSTR, UINT16 *);
extern NTSTATUS yad_space(void *, UINT64 *, UINT64 *);

static MountData *data(FSP_FILE_SYSTEM *fs) { return fs->UserContext; }

/* CanDelete проверяет каталог. На время фактического удаления обработчик Rust защищает путь. */
static BOOLEAN is_delete_request(const FSP_FSCTL_TRANSACT_REQ *request) {
    if (request->Kind == FspFsctlTransactCleanupKind)
        return request->Req.Cleanup.Delete;
    if (request->Kind != FspFsctlTransactSetInformationKind)
        return FALSE;
    switch (request->Req.SetInformation.FileInformationClass) {
    case 13: /* FileDispositionInformation */
    case 64: /* FileDispositionInformationEx */
        /* Младший бит означает удаление в обоих классах и доступен в SDK WinFsp 1.6. */
        return request->Req.SetInformation.Info.Disposition.Delete;
    default:
        return FALSE;
    }
}
static NTSTATUS enter_operation(FSP_FILE_SYSTEM *fs, FSP_FSCTL_TRANSACT_REQ *request,
    FSP_FSCTL_TRANSACT_RSP *response) {
    return is_delete_request(request) ? STATUS_SUCCESS : FspFileSystemOpEnter(fs, request, response);
}
static NTSTATUS leave_operation(FSP_FILE_SYSTEM *fs, FSP_FSCTL_TRANSACT_REQ *request,
    FSP_FSCTL_TRANSACT_RSP *response) {
    return is_delete_request(request) ? STATUS_SUCCESS : FspFileSystemOpLeave(fs, request, response);
}

static NTSTATUS volume_info(FSP_FILE_SYSTEM *fs, FSP_FSCTL_VOLUME_INFO *info) {
    MountData *mount = data(fs);
    info->VolumeLabelLength = (UINT16)(wcslen(mount->label) * sizeof(WCHAR));
    memcpy(info->VolumeLabel, mount->label, info->VolumeLabelLength);
    return yad_space(mount->volume, &info->TotalSize, &info->FreeSize);
}

static NTSTATUS security(FSP_FILE_SYSTEM *fs, PVOID handle, PSECURITY_DESCRIPTOR buffer, SIZE_T *size) {
    PSECURITY_DESCRIPTOR sd = data(fs)->security;
    SIZE_T length = GetSecurityDescriptorLength(sd);
    if (!size) return STATUS_SUCCESS;
    SIZE_T capacity = *size;
    *size = length;
    if (capacity < length) return STATUS_BUFFER_OVERFLOW;
    if (buffer) memcpy(buffer, sd, length);
    return STATUS_SUCCESS;
}

static NTSTATUS by_name(FSP_FILE_SYSTEM *fs, PWSTR name, PUINT32 attrs, PSECURITY_DESCRIPTOR sd, SIZE_T *size) {
    UINT32 attributes;
    NTSTATUS result = yad_lookup(data(fs)->volume, name, &attributes);
    if (!NT_SUCCESS(result)) return result;
    if (attrs) *attrs = attributes;
    return security(fs, NULL, sd, size);
}

static NTSTATUS create(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 access, UINT32 attrs,
    PSECURITY_DESCRIPTOR sd, UINT64 allocation, PVOID *handle, FSP_FSCTL_FILE_INFO *info) {
    return yad_open(data(fs)->volume, name, TRUE, options, handle, info);
}
static NTSTATUS open_file(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 access,
    PVOID *handle, FSP_FSCTL_FILE_INFO *info) {
    return yad_open(data(fs)->volume, name, FALSE, options, handle, info);
}
static NTSTATUS overwrite(FSP_FILE_SYSTEM *fs, PVOID handle, UINT32 attrs, BOOLEAN replace,
    UINT64 allocation, FSP_FSCTL_FILE_INFO *info) {
    return yad_resize(data(fs)->volume, handle, 0, FALSE, info);
}
static NTSTATUS file_info(FSP_FILE_SYSTEM *fs, PVOID handle, FSP_FSCTL_FILE_INFO *info) {
    return yad_info(data(fs)->volume, handle, info);
}
static NTSTATUS set_basic_info(FSP_FILE_SYSTEM *fs, PVOID handle, UINT32 attrs, UINT64 created,
    UINT64 accessed, UINT64 written, UINT64 changed, FSP_FSCTL_FILE_INFO *info) {
    NTSTATUS result = file_info(fs, handle, info);
    if (!NT_SUCCESS(result)) return result;
    /* CopyFile passes the source's recall hint to the new file. Availability is
       determined by the destination's local data and must not be copied. */
    if ((attrs != INVALID_FILE_ATTRIBUTES &&
         ((attrs ^ info->FileAttributes) & ~FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)) ||
        (created && created != info->CreationTime) || (accessed && accessed != info->LastAccessTime) ||
        (written && written != info->LastWriteTime) || (changed && changed != info->ChangeTime))
        return STATUS_INVALID_DEVICE_REQUEST;
    return STATUS_SUCCESS;
}
static NTSTATUS read_file(FSP_FILE_SYSTEM *fs, PVOID handle, PVOID buffer, UINT64 offset,
    ULONG length, PULONG count) {
    return yad_read(data(fs)->volume, handle, buffer, offset, length, count);
}
static NTSTATUS write_file(FSP_FILE_SYSTEM *fs, PVOID handle, PVOID buffer, UINT64 offset, ULONG length,
    BOOLEAN append, BOOLEAN constrained, PULONG count, FSP_FSCTL_FILE_INFO *info) {
    return yad_write(data(fs)->volume, handle, buffer, offset, length, append, constrained, count, info);
}
static NTSTATUS flush(FSP_FILE_SYSTEM *fs, PVOID handle, FSP_FSCTL_FILE_INFO *info) {
    return handle ? yad_flush(data(fs)->volume, handle, info) : STATUS_SUCCESS;
}
static NTSTATUS resize(FSP_FILE_SYSTEM *fs, PVOID handle, UINT64 size, BOOLEAN allocation, FSP_FSCTL_FILE_INFO *info) {
    return yad_resize(data(fs)->volume, handle, size, allocation, info);
}
static NTSTATUS can_delete(FSP_FILE_SYSTEM *fs, PVOID handle, PWSTR name) {
    return yad_can_delete(data(fs)->volume, handle);
}
static void cleanup(FSP_FILE_SYSTEM *fs, PVOID handle, PWSTR name, ULONG flags) {
    if (flags & FspCleanupDelete) yad_remove(data(fs)->volume, handle);
}
static void close_file(FSP_FILE_SYSTEM *fs, PVOID handle) { yad_close(data(fs)->volume, handle); }
static NTSTATUS rename_file(FSP_FILE_SYSTEM *fs, PVOID handle, PWSTR name, PWSTR dest, BOOLEAN replace) {
    return yad_rename(data(fs)->volume, handle, dest, replace);
}

typedef struct {
    void *buffer;
    ULONG length;
    PULONG count;
} DirectoryPage;

BOOLEAN yad_fill(void *context, PCWSTR name, UINT16 length, const FSP_FSCTL_FILE_INFO *info) {
    DirectoryPage *page = context;
    union {
        FSP_FSCTL_DIR_INFO entry;
        BYTE bytes[sizeof(FSP_FSCTL_DIR_INFO) + 255 * sizeof(WCHAR)];
    } item = {0};
    if (length > 255) return FALSE;
    item.entry.Size = (UINT16)(sizeof item.entry + length * sizeof(WCHAR));
    item.entry.FileInfo = *info;
    memcpy(item.entry.FileNameBuf, name, length * sizeof(WCHAR));
    return FspFileSystemAddDirInfo(&item.entry, page->buffer, page->length, page->count);
}
static NTSTATUS directory(FSP_FILE_SYSTEM *fs, PVOID handle, PWSTR pattern, PWSTR marker,
    PVOID buffer, ULONG length, PULONG count) {
    DirectoryPage page = { buffer, length, count };
    NTSTATUS result = yad_directory(data(fs)->volume, handle, marker, &page,
        length / sizeof(FSP_FSCTL_DIR_INFO) + 1);
    if (result == STATUS_BUFFER_OVERFLOW) return STATUS_SUCCESS;
    if (NT_SUCCESS(result)) FspFileSystemAddDirInfo(NULL, buffer, length, count);
    return result;
}
static NTSTATUS dir_info_by_name(FSP_FILE_SYSTEM *fs, PVOID parent, PWSTR name, FSP_FSCTL_DIR_INFO *entry) {
    UINT16 length;
    NTSTATUS result = yad_find_entry(data(fs)->volume, parent, name, &entry->FileInfo, entry->FileNameBuf, &length);
    if (NT_SUCCESS(result)) entry->Size = (UINT16)(sizeof *entry + length * sizeof(WCHAR));
    return result;
}

static FSP_FILE_SYSTEM_INTERFACE operations = {
    .GetVolumeInfo = volume_info, .GetSecurityByName = by_name, .Create = create, .Open = open_file,
    .Overwrite = overwrite, .Cleanup = cleanup, .Close = close_file, .Read = read_file,
    .Write = write_file, .Flush = flush, .GetFileInfo = file_info, .SetBasicInfo = set_basic_info, .SetFileSize = resize,
    .CanDelete = can_delete, .Rename = rename_file, .GetSecurity = security, .ReadDirectory = directory,
    .GetDirInfoByName = dir_info_by_name
};

static NTSTATUS owner_security(PSECURITY_DESCRIPTOR *result) {
    HANDLE token;
    DWORD length;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } user;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return FspNtStatusFromWin32(GetLastError());
    BOOL ok = GetTokenInformation(token, TokenUser, &user, sizeof user, &length);
    DWORD error = ok ? 0 : GetLastError();
    CloseHandle(token);
    if (!ok) return FspNtStatusFromWin32(error);
    PWSTR sid;
    if (!ConvertSidToStringSidW(user.user.User.Sid, &sid)) return FspNtStatusFromWin32(GetLastError());
    WCHAR descriptor[1024];
    swprintf_s(descriptor, 1024, L"O:%lsG:%lsD:P(A;;FA;;;%ls)(A;;FA;;;SY)", sid, sid, sid);
    LocalFree(sid);
    return ConvertStringSecurityDescriptorToSecurityDescriptorW(descriptor, SDDL_REVISION_1, result, NULL)
        ? STATUS_SUCCESS : FspNtStatusFromWin32(GetLastError());
}

NTSTATUS yad_mount(void *volume, WCHAR letter, PCWSTR label, UINT32 serial, FSP_FILE_SYSTEM **out) {
    FSP_FSCTL_VOLUME_PARAMS params = {0};
    params.SectorSize = 512;
    params.SectorsPerAllocationUnit = 8;
    params.MaxComponentLength = 255;
    params.VolumeSerialNumber = serial;
    params.FileInfoTimeout = 1000;
    params.CasePreservedNames = 1;
    params.UnicodeOnDisk = 1;
    params.PersistentAcls = 1;
    params.UmFileContextIsUserContext2 = 1;
    params.PassQueryDirectoryFileName = 1;
    params.FlushAndPurgeOnCleanup = 1;
    wcscpy_s(params.FileSystemName, _countof(params.FileSystemName), L"YadClient");
    MountData *mount = calloc(1, sizeof *mount);
    if (!mount) return STATUS_INSUFFICIENT_RESOURCES;
    mount->volume = volume;
    wcsncpy_s(mount->label, _countof(mount->label), label, _TRUNCATE);
    NTSTATUS result = owner_security(&mount->security);
    FSP_FILE_SYSTEM *fs = NULL;
    if (NT_SUCCESS(result)) result = FspFileSystemCreate(L"" FSP_FSCTL_DISK_DEVICE_NAME, &params, &operations, &fs);
    if (NT_SUCCESS(result)) {
        fs->UserContext = mount;
        FspFileSystemSetOperationGuard(fs, enter_operation, leave_operation);
        WCHAR point[] = {letter, L':', 0};
        result = FspFileSystemSetMountPoint(fs, point);
        if (NT_SUCCESS(result)) result = FspFileSystemStartDispatcher(fs, 0);
    }
    if (!NT_SUCCESS(result)) {
        if (fs) FspFileSystemDelete(fs);
        LocalFree(mount->security);
        free(mount);
        return result;
    }
    *out = fs;
    return STATUS_SUCCESS;
}
void yad_unmount(FSP_FILE_SYSTEM *fs) {
    MountData *mount = data(fs);
    /* Драйвер 1.6 принимает первоначальную команду завершения диспетчера. */
    if (!*FspSxsIdent() && !NT_SUCCESS(FspFsctlStop0(fs->VolumeHandle)))
        FspFsctlStop(fs->VolumeHandle);
    FspFileSystemStopDispatcher(fs);
    FspFileSystemDelete(fs);
    LocalFree(mount->security);
    free(mount);
}
