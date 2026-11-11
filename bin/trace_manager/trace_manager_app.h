#ifndef TRACE_MANAGER_APP_H
#define TRACE_MANAGER_APP_H

#include <thread>
#include <atomic>
#include <memory>
#include <mutex>
#include <lib/zx/vmo.h>
#include <lib/zx/resource.h>
#include "lib/fsl/tasks/message_loop.h"
#include "trace_manager.h"
#include <zircon/device/ktrace.h>

class TraceManagerApp {
public:
    explicit TraceManagerApp(component::ApplicationContext* context);
    ~TraceManagerApp();

    void StartTraceServiceConnection();

private:
    TraceManagerApp(const TraceManagerApp&) = delete;
    TraceManagerApp& operator=(const TraceManagerApp&) = delete;

    void ConnectTraceServiceThreadFunc();

    zx_status_t CreateTraceVmo(const char** failure_stage);

    zx_status_t GetRootResource(zx_handle_t* root_resource);
    zx_status_t GetTraceBufferInfoOnce(nbl_trace_buf_info_t* buf_info,
                                       const char** failure_stage);
    void ReportTraceVmoInitFailure(const char* stage, zx_status_t status);
    void ClearTraceVmoInitFailure();

    void StopTraceServiceThread();

    std::thread trace_service_thread_;
    std::atomic<bool> stop_trace_service_thread_;
    nbl_trace_buf_info_t ktrace_buf_info_;
    std::unique_ptr<tracing::TraceManager> trace_svc_;
    const char* last_trace_vmo_failure_stage_ = nullptr;
    zx_status_t last_trace_vmo_failure_status_ = ZX_OK;
};

#endif // TRACE_MANAGER_APP_H
