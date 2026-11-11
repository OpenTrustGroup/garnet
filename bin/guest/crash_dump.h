#include "garnet/lib/machina/guest.h"

typedef struct nbl_crash_dump_task_args {
  machina::Guest* guest;
  zx_handle_t stop_event;
} nbl_crash_dump_task_args_t;

int nbl_crash_dump_process(void* args);
