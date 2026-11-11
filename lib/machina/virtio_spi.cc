// SPDX-License-Identifier: BSD-3-Clause

#include "garnet/lib/machina/virtio_spi.h"
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <fbl/intrusive_hash_table.h>
#include <fbl/unique_ptr.h>
#include <new>
#include <mutex>
#include <thread>
#include "lib/fxl/logging.h"
#include <zircon/process.h>
#include <zircon/syscalls.h>
namespace machina {
#define VIRTIO_SPI_F_ZERO_LENGTH_REQUEST	0
#define VIRTIO_SPI_F_CS_RESULT	1
#define VIRTIO_SPI_MSG_OK	0
#define VIRTIO_SPI_MSG_ERR	1
#define VIRTIO_SPI_MSG_BUSY	2

constexpr uint32_t kSpiMaxTransferSize = 65536;
constexpr uint32_t kSpiMinSpeedHz = 10000;
constexpr uint8_t kSpiBitsPerWord = 8;
constexpr uint32_t kSpiSupportedMode = GRT_SPI_MODE_CPHA | GRT_SPI_MODE_CPOL |
	GRT_SPI_MODE_LSB_FIRST | GRT_SPI_MODE_LOOP;

static bool spi_guest_range_valid(const PhysMem& phys_mem, uint64_t addr,
				  uint32_t len) {
	const uint64_t phys_base = phys_mem.phys_base();
	const size_t mem_size = phys_mem.size();

	return addr >= phys_base && len <= mem_size &&
		addr - phys_base <= mem_size - len;
}

struct native_spi_dev {
	/* queue(0) transfer handling and the CS worker can both lazily open the
	 * same devfs node. Keep fd creation/destruction serialized. */
	std::mutex open_lock;
	int fd = -1;
	int bus = -1;
	int chip_select = 0;
};

struct virtio_spi_transfer_head {
	uint32_t spi_clk_hz;
	uint32_t bus;
	uint32_t mode;
	uint32_t speed_hz;
	uint32_t word_delay_usecs;
	uint32_t len;
	uint16_t delay_usecs;
	uint8_t chip_select;
	uint8_t bits_per_word;
	uint8_t cs_change;
	uint8_t tx_en;
	uint8_t rx_en;
	uint64_t send_time;
};

struct virtio_spi_transfer_end {
	int result;
	uint64_t time;
};

struct virtio_spi_req {
	struct virtio_spi_transfer_head *head;
	uint64_t rx_pa_buf;
	uint64_t tx_pa_buf;
};

struct virtio_spi_cs {
	bool enable;
	uint32_t bus;
};
struct virtio_spi_cs_result {
	uint8_t status;
};

static_assert(sizeof(virtio_spi_transfer_head) == 40,
	"virtio-SPI request ABI changed");
static_assert(sizeof(virtio_spi_transfer_end) == 16,
	"virtio-SPI response ABI changed");
static_assert(sizeof(virtio_spi_cs) == 8, "virtio-SPI CS ABI changed");
static_assert(sizeof(virtio_spi_cs_result) == 1, "virtio-SPI CS response ABI changed");

static bool spi_read_desc(VirtioQueue* queue, uint16_t index,
			  size_t expected_len, bool writable, bool has_next,
			  virtio_desc_t* desc, const char* name) {
	zx_status_t status = queue->ReadDesc(index, desc);

	if (status != ZX_OK || desc->addr == nullptr ||
		desc->len != expected_len || desc->writable != writable ||
		desc->has_next != has_next) {
		FXL_LOG(ERROR) << "invalid virtio-spi " << name
			<< " descriptor index=" << index << " status=" << status
			<< " expected_len=" << expected_len;
		if (status == ZX_OK)
			FXL_LOG(ERROR) << "virtio-spi descriptor actual_len=" << desc->len
				<< " writable=" << desc->writable
				<< " has_next=" << desc->has_next;
		return false;
	}

	return true;
}

static bool spi_transfer_valid(const PhysMem& phys_mem,
			       const virtio_spi_transfer_head& head,
			       const virtio_spi_req& req) {
	return head.bus < MAX_SPI_DEVICE_NUM && head.len > 0 &&
		head.len <= kSpiMaxTransferSize &&
		spi_guest_range_valid(phys_mem, req.tx_pa_buf, head.len) &&
		spi_guest_range_valid(phys_mem, req.rx_pa_buf, head.len) &&
		head.spi_clk_hz > 0 && head.speed_hz >= kSpiMinSpeedHz &&
		head.bits_per_word == kSpiBitsPerWord &&
		!(head.mode & ~kSpiSupportedMode) &&
		head.word_delay_usecs == 0 && head.delay_usecs == 0;
}

/*
 * Per-device struct
 */
struct virtio_spi {
	struct native_spi_dev *native_spi[MAX_SPI_DEVICE_NUM];
};
/* MT8668 exposes the SPI buses selected by each guest's virtio DT nodes. */
static const char native_spi_configs[] =
	"0.0,1.0,4.0";
static int dm_strtol(const char *s, char **end, unsigned int base, long *val)
{
	if (!s)
		return -1;
	errno = 0;
	*val = strtol(s, end, base);
	if ((end && *end == s) || errno == ERANGE)
		return -1;
	return 0;
}
static int dm_strtoi(const char *s, char **end, unsigned int base, int *val)
{
	long l_val;
	int ret;
	l_val = 0;
	ret = dm_strtol(s, end, base, &l_val);
	if (ret == 0)
		*val = (int)l_val;
	return ret;
}
static int virtio_spi_parse(struct virtio_spi *vspi, char *optstr)
{
	int bus = 0, chip = 0;
	int n_spi = 0;
	char *cstr, *lstr, *tmp;
	tmp = optstr;
	while ((cstr = strsep(&tmp, ",")) != NULL) {
		if (cstr[0] == '\0')
			continue;
		lstr = strsep(&cstr, ".");
		if (!lstr || !cstr || lstr[0] == '\0' || cstr[0] == '\0')
			continue;

		if (dm_strtoi(lstr, NULL, 10, &bus) || (bus < 0) ||
			(bus >= MAX_SPI_DEVICE_NUM))
			continue;

		if (dm_strtoi(cstr, NULL, 10, &chip) || chip < 0)
			continue;
		if (n_spi >= MAX_SPI_DEVICE_NUM) {
			FXL_LOG(ERROR) << "too many adapter, only support " << MAX_SPI_DEVICE_NUM;
			return 0;
		}
		vspi->native_spi[n_spi] = new (std::nothrow) native_spi_dev;
		if (!vspi->native_spi[n_spi]) {
			FXL_LOG(ERROR) << "failed to allocate native spi config";
			return 0;
		}
		vspi->native_spi[n_spi]->bus = bus;
		vspi->native_spi[n_spi]->chip_select = chip;
		n_spi++;
	}

	return n_spi;
}
static struct native_spi_dev *native_spi_find(struct virtio_spi *vspi, int bus)
{
	int i = 0;
	if (!vspi)
		return NULL;
	if (bus < 0 || bus >= kSpiNodesCount)
		return NULL;
	for (i =0; i< MAX_SPI_DEVICE_NUM; i++) {
		if (!vspi->native_spi[i]) {
			continue;
		}
		if (vspi->native_spi[i]->bus == bus) {
			return vspi->native_spi[i];
		}
	}
	return NULL;
}

/* The platform SPI driver and Machina are started independently.  Do not
 * permanently disable the virtio device just because the devfs node was not
 * published during VirtioSPI construction; retry the open when a guest first
 * uses the controller. */
static bool native_spi_ensure_open(struct native_spi_dev *native_spi)
{
	int fd;

	if (!native_spi || native_spi->bus < 0 || native_spi->bus >= kSpiNodesCount)
		return false;
	std::lock_guard<std::mutex> lock(native_spi->open_lock);
	if (native_spi->fd >= 0)
		return true;

	fd = open(kSpiNodes[native_spi->bus], O_RDWR);
	if (fd < 0) {
		FXL_LOG(ERROR) << "failed to open spi dev " << native_spi->bus
				   << " (" << kSpiNodes[native_spi->bus]
				   << "), errno=" << errno;
		return false;
	}

	native_spi->fd = fd;
	return true;
}

uint8_t VirtioSPI::native_spi_proc(struct virtio_spi *vspi,
				  struct virtio_spi_req *req)
{
	struct native_spi_dev *native_spi;
	zx_status_t status;
	native_spi = native_spi_find(vspi, req->head->bus);
	if (!native_spi) {
		FXL_LOG(ERROR) << __func__ << ": could not find device for addr\n";
		return VIRTIO_SPI_MSG_ERR;
	}
	if (req->head->chip_select != native_spi->chip_select) {
		FXL_LOG(ERROR) << __func__ << ": invalid chip select "
				   << req->head->chip_select << " for bus " << req->head->bus;
		return VIRTIO_SPI_MSG_ERR;
	}
	if (!native_spi_ensure_open(native_spi)) {
		FXL_LOG(ERROR) << __func__ << ": invalid spi fd for bus " << req->head->bus;
		return VIRTIO_SPI_MSG_ERR;
	}

	trans[req->head->bus].trans_head.spi_clk_hz = req->head->spi_clk_hz;
	trans[req->head->bus].trans_head.bus = req->head->bus;
	trans[req->head->bus].trans_head.mode = req->head->mode;
	trans[req->head->bus].trans_head.speed_hz = req->head->speed_hz;
	trans[req->head->bus].trans_head.word_delay_usecs = req->head->word_delay_usecs;
	trans[req->head->bus].trans_head.len = req->head->len;
	trans[req->head->bus].trans_head.delay_usecs = req->head->delay_usecs;
	trans[req->head->bus].trans_head.chip_select = req->head->chip_select;
	trans[req->head->bus].trans_head.bits_per_word = req->head->bits_per_word;
	trans[req->head->bus].trans_head.cs_change = req->head->cs_change;

	trans[req->head->bus].tx = req->tx_pa_buf;
	trans[req->head->bus].rx = req->rx_pa_buf;
	trans[req->head->bus].size = req->head->len;

	const PhysMem& mem = phys_mem();
	auto* tx = mem.as<uint8_t>(req->tx_pa_buf - mem.phys_base(), req->head->len);
	auto* rx = mem.as<uint8_t>(req->rx_pa_buf - mem.phys_base(), req->head->len);
	/* The DDK DMA engine reads guest TX and writes guest RX memory. */
	zx_cache_flush(tx, req->head->len, ZX_CACHE_FLUSH_DATA);
	zx_cache_flush(rx, req->head->len,
		ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
	status = ioctl_grt_spi_dma_transfer(native_spi->fd,
		&trans[req->head->bus]);
	zx_cache_flush(rx, req->head->len,
		ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
	if (status != ZX_OK)
		FXL_LOG(ERROR) << "virtio-spi DMA ioctl failed bus="
			<< req->head->bus << " status=" << status;
	if (status != ZX_OK) {
		status = VIRTIO_SPI_MSG_ERR;
	} else {
		status = VIRTIO_SPI_MSG_OK;
	}

	return status;
}

zx_status_t VirtioSPI::HandleSPICommandCs(VirtioQueue* queue, uint16_t head)
{
	virtio_desc_t request_desc;
	virtio_desc_t response_desc;
	virtio_spi_cs request;
	virtio_spi_cs_result response = { VIRTIO_SPI_MSG_ERR };
	grt_spi_cs_t cs;
	native_spi_dev* native_spi;
	zx_status_t status = queue->ReadDesc(head, &request_desc);
	bool has_result;

	if (status != ZX_OK || request_desc.addr == nullptr ||
	    request_desc.len != sizeof(request) || request_desc.writable) {
		FXL_LOG(ERROR) << "virtio-spi invalid CS request descriptor";
		return queue->Return(head, 0);
	}
	has_result = request_desc.has_next;
	if (has_result && !spi_read_desc(queue, request_desc.next,
			sizeof(response), true, false, &response_desc,
			"CS response"))
		return queue->Return(head, 0);

	memcpy(&request, request_desc.addr, sizeof(request));
	status = ZX_ERR_NOT_FOUND;
	native_spi = native_spi_find(vspi, request.bus);
	if (native_spi_ensure_open(native_spi)) {
		cs.bus = request.bus;
		cs.enable = request.enable;
		status = ioctl_grt_spi_set_cs(native_spi->fd, &cs);
	}
	if (status == ZX_OK)
		response.status = VIRTIO_SPI_MSG_OK;
	else if (status == ZX_ERR_ALREADY_BOUND || status == ZX_ERR_SHOULD_WAIT)
		response.status = VIRTIO_SPI_MSG_BUSY;
	if (status != ZX_OK && status != ZX_ERR_ALREADY_BOUND &&
	    status != ZX_ERR_SHOULD_WAIT)
		FXL_LOG(ERROR) << "virtio-spi CS ioctl failed bus="
			<< request.bus << " status=" << status;
	if (has_result)
		memcpy(response_desc.addr, &response, sizeof(response));
	return queue->Return(head, has_result ? sizeof(response) : 0);
}

int VirtioSPI::XferQueueThread(void* ctx)
{
	VirtioSPI* spi = reinterpret_cast<VirtioSPI*>(ctx);
	VirtioQueue* queue = spi->queue(0);

	while (spi->xfer_thread_run_.load()) {
		uint16_t head;
		uint32_t used = 0;
		zx_signals_t observed = 0;
		zx_status_t status = queue->NextAvail(&head);

		if (status == ZX_ERR_SHOULD_WAIT) {
			status = zx_object_wait_one(queue->event(),
				VirtioQueue::SIGNAL_QUEUE_AVAIL, ZX_TIME_INFINITE,
				&observed);
			if (status != ZX_OK && spi->xfer_thread_run_.load()) {
				FXL_LOG(ERROR) << "virtio-spi transfer wait failed: " << status;
				break;
			}
			continue;
		}
		if (status != ZX_OK) {
			FXL_LOG(ERROR) << "virtio-spi failed to get descriptor: " << status;
			continue;
		}
		status = spi->HandleSPICommand(queue, head, &used);
		zx_status_t return_status = queue->Return(head, used);
		if (return_status != ZX_OK) {
			FXL_LOG(ERROR) << "virtio-spi failed to return descriptor: "
					   << return_status;
			break;
		}
		if (status == ZX_ERR_STOP)
			break;
		if (status != ZX_OK)
			FXL_LOG(ERROR) << "virtio-spi transfer handler failed: " << status;
	}

	return 0;
}

int VirtioSPI::CsQueueThread(void* ctx)
{
	VirtioSPI* spi = reinterpret_cast<VirtioSPI*>(ctx);
	VirtioQueue* cs_queue = spi->queue(1);

	while (spi->cs_thread_run_.load()) {
		uint16_t head;
		zx_signals_t observed = 0;
		zx_status_t status = cs_queue->NextAvail(&head);

		if (status == ZX_ERR_SHOULD_WAIT) {
			/* Kick signals this event. NextAvail clears it when the queue
			 * drains, so do not clear it here and race with a new kick. */
			status = zx_object_wait_one(cs_queue->event(),
				VirtioQueue::SIGNAL_QUEUE_AVAIL, ZX_TIME_INFINITE,
				&observed);
			if (status != ZX_OK && spi->cs_thread_run_.load()) {
				FXL_LOG(ERROR) << "virtio-spi CS wait failed: " << status;
				break;
			}
			continue;
		}
		if (status != ZX_OK) {
			FXL_LOG(ERROR) << "virtio-spi failed to get CS descriptor: " << status;
			break;
		}

		status = spi->HandleSPICommandCs(cs_queue, head);
		if (status != ZX_OK)
			FXL_LOG(ERROR) << "virtio-spi-cs handler failed: " << status;
	}

	return 0;
}

VirtioSPI::VirtioSPI(const PhysMem& phys_mem)
	/* This SPI frontend uses PCI INTx. Advertising MSI-X currently routes
	 * completions to ITS events that the guest has not mapped. Use the same
	 * PCI interrupt configuration as RTC/EINT so Return wakes the guest. */
	: VirtioDeviceBase(phys_mem, Transport::PCI, false) {
	int i = 0, spi_cnt = 0;
	char * opts = strdup(native_spi_configs);
	if (!opts) {
		FXL_LOG(ERROR) << "failed to duplicate SPI configuration";
		return;
	}
	vspi = (struct virtio_spi *)calloc(1, sizeof(struct virtio_spi));
	if (!vspi) {
		FXL_LOG(ERROR) << ("calloc returns NULL\n");
		free(opts);
		return;
	}
	memset(vspi, 0, sizeof(struct virtio_spi));
	spi_cnt = virtio_spi_parse(vspi, opts);
	if (spi_cnt <= 0) {
		FXL_LOG(ERROR) << "failed to parse spidev\n";
		free(opts);
		return;
	}
	config_.spi_num = spi_cnt;
	for (i = 0; i < spi_cnt; i++) {
		config_.bus[i] = vspi->native_spi[i]->bus;
		config_.chip_select[i] = vspi->native_spi[i]->chip_select;
	}
	free(opts);
	add_device_features((1 << VIRTIO_SPI_F_ZERO_LENGTH_REQUEST) |
		(1 << VIRTIO_SPI_F_CS_RESULT));
	for (i = 0; i < spi_cnt; i++) {
		int bus = vspi->native_spi[i]->bus;
		if (bus >= kSpiNodesCount) {
			FXL_LOG(ERROR) << "invalid spi bus " << bus;
			continue;
		}
		/* This may legitimately fail during early boot, before the platform
		 * driver has published its devfs child. native_spi_ensure_open()
		 * retries on the first guest request. */
		(void)native_spi_ensure_open(vspi->native_spi[i]);
	}

	xfer_thread_run_.store(true);
	int ret = thrd_create_with_name(&xfer_thread_, VirtioSPI::XferQueueThread,
		this, "virtio-spi-xfer");
	if (ret != thrd_success) {
		xfer_thread_run_.store(false);
		FXL_LOG(ERROR) << "Failed to start transfer queue thread: " << ret;
		return;
	}
	xfer_thread_started_ = true;
	cs_thread_run_.store(true);
	ret = thrd_create_with_name(&cs_thread_, VirtioSPI::CsQueueThread, this,
		"virtio-spi-cs");
	if (ret != thrd_success) {
		cs_thread_run_.store(false);
		FXL_LOG(ERROR) << "Failed to start cs queue thread: " << ret;
		xfer_thread_run_.store(false);
		zx_object_signal(queue(0)->event(), 0,
			VirtioQueue::SIGNAL_QUEUE_AVAIL);
		thrd_join(xfer_thread_, NULL);
		xfer_thread_started_ = false;
		return;
	}
	cs_thread_started_ = true;
}

VirtioSPI::~VirtioSPI() {
	int i;

	xfer_thread_run_.store(false);
	if (xfer_thread_started_) {
		zx_object_signal(queue(0)->event(), 0,
			VirtioQueue::SIGNAL_QUEUE_AVAIL);
		thrd_join(xfer_thread_, NULL);
		xfer_thread_started_ = false;
	}
	cs_thread_run_.store(false);
	if (cs_thread_started_) {
		zx_object_signal(queue(1)->event(), 0,
			VirtioQueue::SIGNAL_QUEUE_AVAIL);
		thrd_join(cs_thread_, NULL);
		cs_thread_started_ = false;
	}
	ReleaseSpiTrans();
	if (vspi) {
		for (i = 0; i < MAX_SPI_DEVICE_NUM; i++) {
			delete vspi->native_spi[i];
		}
	}
	free(vspi);
}

zx_status_t machina::VirtioSPI::ReleaseSpiTrans(void) {
	int i;

	if (!vspi) {
		return ZX_OK;
	}

	for (i = 0; i < MAX_SPI_DEVICE_NUM; i++) {
		if (!vspi->native_spi[i]) {
			continue;
		}
		std::lock_guard<std::mutex> lock(vspi->native_spi[i]->open_lock);
		if (vspi->native_spi[i]->fd >= 0) {
			close(vspi->native_spi[i]->fd);
			vspi->native_spi[i]->fd = -1;
		}
	}

	fd = -1;
	return ZX_OK;
}

zx_status_t VirtioSPI::HandleSPICommand(VirtioQueue* queue,
                                        uint16_t head,
                                        uint32_t* used) {
	virtio_desc_t request_head_desc;
	virtio_desc_t request_tx_pa_desc;
	virtio_desc_t request_rx_pa_desc;
	virtio_desc_t request_end_desc;
	struct virtio_spi_transfer_head request_head;
	struct virtio_spi_transfer_end response = {};
	struct virtio_spi_req req = {};

	response.result = VIRTIO_SPI_MSG_ERR;

	if (!spi_read_desc(queue, head, sizeof(request_head), false, true,
			   &request_head_desc, "request header")) {
		return ZX_OK;
	}
	if (!spi_read_desc(queue, request_head_desc.next, sizeof(req.tx_pa_buf),
			   false, true, &request_tx_pa_desc, "TX address")) {
		return ZX_OK;
	}
	if (!spi_read_desc(queue, request_tx_pa_desc.next, sizeof(req.rx_pa_buf),
			   false, true, &request_rx_pa_desc, "RX address")) {
		return ZX_OK;
	}
	if (!spi_read_desc(queue, request_rx_pa_desc.next, sizeof(response), true,
			   false, &request_end_desc, "response")) {
		return ZX_OK;
	}

	memcpy(&request_head, request_head_desc.addr, sizeof(request_head));
	memcpy(&req.tx_pa_buf, request_tx_pa_desc.addr, sizeof(req.tx_pa_buf));
	memcpy(&req.rx_pa_buf, request_rx_pa_desc.addr, sizeof(req.rx_pa_buf));
	req.head = &request_head;
	if (spi_transfer_valid(phys_mem(), request_head, req)) {
		response.result = native_spi_proc(vspi, &req);
	} else {
		FXL_LOG(ERROR) << "invalid virtio-spi transfer bus=" << request_head.bus
			       << " len=" << request_head.len
			       << " speed=" << request_head.speed_hz
			       << " mode=0x" << std::hex << request_head.mode;
	}
	memcpy(request_end_desc.addr, &response, sizeof(response));
	*used += sizeof(response);

	return ZX_OK;
}

}
