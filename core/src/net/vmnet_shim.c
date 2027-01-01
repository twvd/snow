/*
 * A small C layer over Apple's vmnet framework, whose interface takes blocks: Snow's vmnet
 * link (vmnet.rs) calls these plain functions.
 *
 * The interface's events signal a semaphore; the link's receive thread waits on it with a
 * timeout, then reads the frames that came.
 */

#include <dispatch/dispatch.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <vmnet/vmnet.h>

struct snow_vmnet {
    interface_ref iface;
    dispatch_queue_t queue;
    dispatch_semaphore_t rx;
};

static void snow_vmnet_free(struct snow_vmnet *h)
{
    if (h->rx) {
        dispatch_release(h->rx);
    }
    if (h->queue) {
        dispatch_release(h->queue);
    }
    free(h);
}

/*
 * Starts an interface in `mode` (VMNET_SHARED_MODE, VMNET_HOST_MODE, VMNET_BRIDGED_MODE on
 * the host interface `bridge_if`). The emulated adapter keeps its own MAC address. Returns
 * VMNET_SUCCESS with the handle and the largest frame in `out` and `max_packet`, or the
 * failure.
 */
uint32_t snow_vmnet_start(uint32_t mode, const char *bridge_if, struct snow_vmnet **out,
                          uint64_t *max_packet)
{
    struct snow_vmnet *h = calloc(1, sizeof(*h));
    if (!h) {
        return VMNET_MEM_FAILURE;
    }
    h->queue = dispatch_queue_create("dev.thomasw.snow.vmnet", DISPATCH_QUEUE_SERIAL);
    h->rx = dispatch_semaphore_create(0);

    xpc_object_t desc = xpc_dictionary_create(NULL, NULL, 0);
    xpc_dictionary_set_uint64(desc, vmnet_operation_mode_key, mode);
    if (mode == VMNET_BRIDGED_MODE && bridge_if) {
        xpc_dictionary_set_string(desc, vmnet_shared_interface_name_key, bridge_if);
    }
    xpc_dictionary_set_bool(desc, vmnet_allocate_mac_address_key, false);

    dispatch_semaphore_t started = dispatch_semaphore_create(0);
    __block uint32_t status = VMNET_FAILURE;
    __block uint64_t max = 1514;
    h->iface = vmnet_start_interface(desc, h->queue, ^(vmnet_return_t s, xpc_object_t param) {
      status = s;
      if (s == VMNET_SUCCESS && param) {
          max = xpc_dictionary_get_uint64(param, vmnet_max_packet_size_key);
      }
      dispatch_semaphore_signal(started);
    });
    xpc_release(desc);
    if (!h->iface) {
        dispatch_release(started);
        snow_vmnet_free(h);
        return VMNET_FAILURE;
    }
    dispatch_semaphore_wait(started, DISPATCH_TIME_FOREVER);
    dispatch_release(started);
    if (status != VMNET_SUCCESS) {
        snow_vmnet_free(h);
        return status;
    }

    dispatch_semaphore_t rx = h->rx;
    vmnet_interface_set_event_callback(h->iface, VMNET_INTERFACE_PACKETS_AVAILABLE, h->queue,
                                       ^(interface_event_t event, xpc_object_t e) {
                                         (void)event;
                                         (void)e;
                                         dispatch_semaphore_signal(rx);
                                       });
    *out = h;
    *max_packet = max;
    return VMNET_SUCCESS;
}

/* Waits up to `timeout_ms` for frames to come: 1 if they may have, 0 if not */
int snow_vmnet_wait(struct snow_vmnet *h, uint32_t timeout_ms)
{
    dispatch_time_t t = dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout_ms * 1000000);
    return dispatch_semaphore_wait(h->rx, t) == 0;
}

/* Reads a frame into `buf`: its length, 0 if there is none, or minus the failure */
int64_t snow_vmnet_read(struct snow_vmnet *h, uint8_t *buf, size_t len)
{
    struct iovec iov = {.iov_base = buf, .iov_len = len};
    struct vmpktdesc pkt = {.vm_pkt_size = len, .vm_pkt_iov = &iov, .vm_pkt_iovcnt = 1};
    int count = 1;
    vmnet_return_t s = vmnet_read(h->iface, &pkt, &count);
    if (s != VMNET_SUCCESS) {
        return -(int64_t)s;
    }
    return count ? (int64_t)pkt.vm_pkt_size : 0;
}

/* Sends a frame: VMNET_SUCCESS or the failure */
uint32_t snow_vmnet_write(struct snow_vmnet *h, const uint8_t *buf, size_t len)
{
    struct iovec iov = {.iov_base = (void *)buf, .iov_len = len};
    struct vmpktdesc pkt = {.vm_pkt_size = len, .vm_pkt_iov = &iov, .vm_pkt_iovcnt = 1};
    int count = 1;
    return vmnet_write(h->iface, &pkt, &count);
}

/* Stops the interface and frees the handle */
void snow_vmnet_stop(struct snow_vmnet *h)
{
    vmnet_interface_set_event_callback(h->iface, VMNET_INTERFACE_PACKETS_AVAILABLE, NULL, NULL);
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    vmnet_return_t s = vmnet_stop_interface(h->iface, h->queue, ^(vmnet_return_t r) {
      (void)r;
      dispatch_semaphore_signal(stopped);
    });
    if (s == VMNET_SUCCESS) {
        dispatch_semaphore_wait(stopped, DISPATCH_TIME_FOREVER);
    }
    dispatch_release(stopped);
    snow_vmnet_free(h);
}

/*
 * The host interfaces a bridged interface can be on, each followed by a newline, into `buf`
 * (cut short if it is too small): the bytes written
 */
size_t snow_vmnet_bridge_interfaces(char *buf, size_t len)
{
    __block size_t used = 0;
    if (len == 0) {
        return 0;
    }
    buf[0] = 0;
    xpc_object_t list = vmnet_copy_shared_interface_list();
    if (!list) {
        return 0;
    }
    xpc_array_apply(list, ^bool(size_t i, xpc_object_t v) {
      (void)i;
      const char *name = xpc_string_get_string_ptr(v);
      size_t n = name ? strlen(name) : 0;
      if (n == 0 || used + n + 1 >= len) {
          return n == 0;
      }
      memcpy(buf + used, name, n);
      buf[used + n] = '\n';
      used += n + 1;
      buf[used] = 0;
      return true;
    });
    xpc_release(list);
    return used;
}
