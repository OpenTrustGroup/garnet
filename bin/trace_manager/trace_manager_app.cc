#include "trace_manager_app.h"
#include <fcntl.h>
#include <inttypes.h>
#include <unistd.h>
#include <iomanip>
#include <zircon/device/ktrace.h>
#include <zircon/device/sysinfo.h>
#include "lib/fxl/logging.h"

#define KRESOURCEPATH "/dev/misc/sysinfo"
#define KTRACE_DEVICE_PATH "/dev/misc/ktrace"

TraceManagerApp::TraceManagerApp(component::ApplicationContext* context)
    : stop_trace_service_thread_(false), ktrace_buf_info_{0, 0} {
    trace_svc_ = std::make_unique<tracing::TraceManager>(context);
}

TraceManagerApp::~TraceManagerApp() {
    StopTraceServiceThread();
}

void TraceManagerApp::StartTraceServiceConnection() {
    StopTraceServiceThread();
    stop_trace_service_thread_ = false;
    trace_service_thread_ = std::thread(&TraceManagerApp::ConnectTraceServiceThreadFunc, this);
}

void TraceManagerApp::StopTraceServiceThread() {
    if (trace_service_thread_.joinable()) {
        stop_trace_service_thread_ = true;
        trace_service_thread_.join();
    }
}

zx_status_t TraceManagerApp::GetRootResource(zx_handle_t* root_resource) {
    if (!root_resource) {
        return ZX_ERR_INVALID_ARGS;
    }

    *root_resource = ZX_HANDLE_INVALID;
    int fd = open(KRESOURCEPATH, O_RDWR);
    if (fd < 0) {
        return ZX_ERR_BAD_PATH;
    }

    zx_handle_t resource = ZX_HANDLE_INVALID;
    ssize_t actual = ioctl_sysinfo_get_root_resource(fd, &resource);
    close(fd);

    if (actual < 0) {
        return static_cast<zx_status_t>(actual);
    }
    if (actual != sizeof(zx_handle_t)) {
        if (resource != ZX_HANDLE_INVALID) {
            zx_handle_close(resource);
        }
        return ZX_ERR_BAD_STATE;
    }
    *root_resource = resource;
    return ZX_OK;
}

zx_status_t TraceManagerApp::GetTraceBufferInfoOnce(nbl_trace_buf_info_t* buf_info,
                                                     const char** failure_stage) {
    if (failure_stage) {
        *failure_stage = "get-buffer";
    }
    if (!buf_info) {
        return ZX_ERR_INVALID_ARGS;
    }

    int ktrace_fd = open(KTRACE_DEVICE_PATH, O_RDWR);
    if (ktrace_fd < 0) {
        if (failure_stage) {
            *failure_stage = "open-ktrace";
        }
        return ZX_ERR_BAD_PATH;
    }

    memset(buf_info, 0, sizeof(*buf_info));
    ssize_t result = fdio_ioctl(ktrace_fd, IOCTL_NBL_TRACE_GET_BUF, NULL, 0,
                                 buf_info, sizeof(*buf_info));
    close(ktrace_fd);

    if (result < 0) {
        return static_cast<zx_status_t>(result);
    }

    if (result != sizeof(*buf_info)) {
        if (failure_stage) {
            *failure_stage = "get-buffer-response";
        }
        return ZX_ERR_BAD_STATE;
    }

    FXL_LOG(INFO) << "nbl_trace: Physical Address: 0x" << std::hex << std::setw(16)
                  << std::setfill('0') << buf_info->phys_addr;
    FXL_LOG(INFO) << "nbl_trace: Buffer Size: " << buf_info->size << " bytes";

    if (buf_info->phys_addr == 0 || buf_info->size == 0) {
        return ZX_ERR_NOT_FOUND;
    }
    return ZX_OK;
}

zx_status_t TraceManagerApp::CreateTraceVmo(const char** failure_stage) {
    if (failure_stage) {
        *failure_stage = "create-vmo";
    }
    uintptr_t trace_mem_pa_ = ktrace_buf_info_.phys_addr;
    size_t trace_mem_sz_ = ktrace_buf_info_.size;
    if (trace_mem_pa_ == 0 || trace_mem_sz_ == 0) {
        if (failure_stage) {
            *failure_stage = "validate-buffer";
        }
        return ZX_ERR_INVALID_ARGS;
    }

    zx_handle_t root_resource = ZX_HANDLE_INVALID;
    zx_status_t status = GetRootResource(&root_resource);
    if (status != ZX_OK) {
        if (failure_stage) {
            *failure_stage = "get-root-resource";
        }
        return status;
    }

    zx::vmo vmo;
    status = zx_vmo_create_physical(root_resource, trace_mem_pa_, trace_mem_sz_,
                                    vmo.reset_and_get_address());
    zx_handle_close(root_resource);

    if (status != ZX_OK) {
        if (failure_stage) {
            *failure_stage = "create-physical-vmo";
        }
        return status;
    }

    status = vmo.set_cache_policy(ZX_CACHE_POLICY_CACHED);
    if (status != ZX_OK) {
        if (failure_stage) {
            *failure_stage = "set-cache-policy";
        }
        return status;
    }

    FXL_CHECK(vmo);
    trace_svc_->SetTraceVmo(std::move(vmo), trace_mem_sz_);
    return ZX_OK;
}

void TraceManagerApp::ReportTraceVmoInitFailure(const char* stage, zx_status_t status) {
    if (last_trace_vmo_failure_stage_ == stage &&
        last_trace_vmo_failure_status_ == status) {
        return;
    }

    last_trace_vmo_failure_stage_ = stage;
    last_trace_vmo_failure_status_ = status;
    FXL_LOG(ERROR) << "nbl_trace: trace VMO init failed: stage=" << stage
                   << " status=" << status;
}

void TraceManagerApp::ClearTraceVmoInitFailure() {
    last_trace_vmo_failure_stage_ = nullptr;
    last_trace_vmo_failure_status_ = ZX_OK;
}

void TraceManagerApp::ConnectTraceServiceThreadFunc() {
    constexpr auto kRetryInterval = std::chrono::milliseconds(100);
    bool trace_info_obtained = false;

    FXL_LOG(INFO) << "nbl_trace: trace_manager thread started";

    while (!stop_trace_service_thread_ && !trace_info_obtained) {
        if (!trace_info_obtained) {
            nbl_trace_buf_info_t buf_info;
            const char* failure_stage = nullptr;
            zx_status_t status = GetTraceBufferInfoOnce(&buf_info, &failure_stage);
            if (status == ZX_OK) {
                ktrace_buf_info_ = buf_info;
                status = CreateTraceVmo(&failure_stage);
                if (status == ZX_OK) {
                    trace_info_obtained = true;
                    stop_trace_service_thread_ = true;
                    ClearTraceVmoInitFailure();
                    FXL_LOG(INFO) << "nbl_trace: trace_manager create vmo successfully";
                } else {
                    ReportTraceVmoInitFailure(failure_stage, status);
                }
            } else if (status == ZX_ERR_NOT_FOUND) {
                ClearTraceVmoInitFailure();
            } else {
                ReportTraceVmoInitFailure(failure_stage, status);
            }
        }

        if (!trace_info_obtained) {
            std::this_thread::sleep_for(kRetryInterval);
        }
    }

    FXL_LOG(INFO) << "nbl_trace: trace_manager thread exiting";
}
