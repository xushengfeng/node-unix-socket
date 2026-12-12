use neon::prelude::*;
use neon::types::buffer::TypedArray;
use std::cell::RefCell;
use std::io::{self, IoSlice, IoSliceMut};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use nix::errno::Errno;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr, recvmsg, sendmsg};

// USocketWrap - 客户端 socket 包装器
pub struct USocketWrap {
    stream: RefCell<Option<UnixStream>>,
    fd: RefCell<Option<RawFd>>,
    paused: Arc<AtomicBool>,
    // 写遇到 EAGAIN 后置位，poll 线程据此监听 POLLOUT 并补发 drain
    write_blocked: Arc<AtomicBool>,
    // 唤醒 pipe：JS 线程写 EAGAIN 时戳一下，让 poll 线程立刻开始监听 POLLOUT
    wake_pipe: RefCell<Option<(RawFd, RawFd)>>,
    callback: Arc<Mutex<Option<Root<JsFunction>>>>,
    thread_handle: RefCell<Option<thread::JoinHandle<()>>>,
    stop_flag: Arc<AtomicBool>,
}

impl Finalize for USocketWrap {}

impl USocketWrap {
    pub fn new() -> Self {
        Self {
            stream: RefCell::new(None),
            fd: RefCell::new(None),
            paused: Arc::new(AtomicBool::new(true)),
            write_blocked: Arc::new(AtomicBool::new(false)),
            wake_pipe: RefCell::new(None),
            callback: Arc::new(Mutex::new(None)),
            thread_handle: RefCell::new(None),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn connect(&self, path: &str) -> Result<RawFd, io::Error> {
        let stream = UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        let fd = stream.as_raw_fd();
        *self.fd.borrow_mut() = Some(fd);
        *self.stream.borrow_mut() = Some(stream);
        Ok(fd)
    }

    pub fn adopt(&self, fd: RawFd) -> Result<(), io::Error> {
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        stream.set_nonblocking(true)?;
        *self.fd.borrow_mut() = Some(fd);
        *self.stream.borrow_mut() = Some(stream);
        Ok(())
    }

    // 返回写入字节数；遇到 EAGAIN 返回 -1，由 JS 保留剩余数据等待 drain 事件。
    pub fn write(&self, data: Option<&[u8]>, fds: Option<&[RawFd]>) -> Result<isize, io::Error> {
        let stream = self.stream.borrow();
        if let Some(stream) = stream.as_ref() {
            let raw_fd = stream.as_raw_fd();
            let data_buf = data.unwrap_or(&[]);
            let iov = [IoSlice::new(data_buf)];

            let result = if let Some(fds) = fds {
                let cmsg = ControlMessage::ScmRights(fds);
                sendmsg::<UnixAddr>(raw_fd, &iov, &[cmsg], MsgFlags::MSG_DONTWAIT, None)
            } else {
                sendmsg::<UnixAddr>(raw_fd, &iov, &[], MsgFlags::MSG_DONTWAIT, None)
            };

            match result {
                Ok(written) => Ok(written as isize),
                Err(Errno::EAGAIN) => {
                    self.write_blocked.store(true, Ordering::Release);
                    self.wake_poll_thread();
                    Ok(-1)
                }
                Err(e) => Err(io::Error::from(e)),
            }
        } else {
            Err(io::Error::new(io::ErrorKind::NotConnected, "Not connected"))
        }
    }

    pub fn read_with_fds(&self, buf: &mut [u8]) -> Result<(usize, Vec<RawFd>), io::Error> {
        let stream = self.stream.borrow();
        if let Some(stream) = stream.as_ref() {
            let raw_fd = stream.as_raw_fd();
            let mut iov = [IoSliceMut::new(buf)];
            let mut cmsg_buf = nix::cmsg_space!([RawFd; 64]);

            let msg = recvmsg::<UnixAddr>(
                raw_fd,
                &mut iov,
                Some(&mut cmsg_buf),
                MsgFlags::MSG_CMSG_CLOEXEC,
            )
            .map_err(io::Error::from)?;

            let mut fds = Vec::new();
            for cmsg in msg.cmsgs() {
                if let ControlMessageOwned::ScmRights(received_fds) = cmsg {
                    fds.extend(received_fds);
                }
            }
            Ok((msg.bytes, fds))
        } else {
            Err(io::Error::new(io::ErrorKind::NotConnected, "Not connected"))
        }
    }

    // 唤醒 poll 线程，使其立刻把 POLLOUT 加进 pollfd
    fn wake_poll_thread(&self) {
        if let Some((_, write_fd)) = *self.wake_pipe.borrow() {
            let byte = 1u8;
            unsafe {
                libc::write(write_fd, &byte as *const u8 as *const libc::c_void, 1);
            }
        }
    }

    pub fn set_callback(&self, callback: Root<JsFunction>) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn start_polling(&self, channel: Channel) {
        let paused = self.paused.clone();
        let write_blocked = self.write_blocked.clone();
        let callback = self.callback.clone();
        let stop = self.stop_flag.clone();
        let fd = *self.fd.borrow();

        if fd.is_none() {
            return;
        }

        let fd = fd.unwrap();

        // 创建唤醒 pipe（读写端均非阻塞），用于 EAGAIN 时立刻叫醒 poll 线程
        if self.wake_pipe.borrow().is_none() {
            *self.wake_pipe.borrow_mut() = make_wake_pipe();
        }
        let wake_read = self.wake_pipe.borrow().map(|(read_fd, _)| read_fd);

        let handle = thread::spawn(move || {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                // 读由 resume/pause 控制；写积压时即使暂停读也要监听 POLLOUT
                let wants_read = !paused.load(Ordering::Relaxed);
                let wants_write = write_blocked.load(Ordering::Acquire);

                let mut events: libc::c_short = 0;
                if wants_read {
                    events |= libc::POLLIN;
                }
                if wants_write {
                    events |= libc::POLLOUT;
                }

                if events == 0 {
                    thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }

                let mut pfds = [
                    libc::pollfd {
                        fd,
                        events,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_read.unwrap_or(-1),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let nfds: libc::nfds_t = if wake_read.is_some() { 2 } else { 1 };

                let ret = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, 100) };
                if ret <= 0 {
                    continue;
                }

                if wake_read.is_some() && pfds[1].revents & libc::POLLIN != 0 {
                    drain_wake_pipe(wake_read.unwrap());
                }

                let pfd = &mut pfds[0];

                if wants_write && pfd.revents & libc::POLLOUT != 0 {
                    write_blocked.store(false, Ordering::Release);
                    emit_event(&channel, &callback, "drain", None, Vec::new());
                }

                if wants_read && pfd.revents & libc::POLLIN != 0 {
                    // 有数据可读 - 先读取数据
                    let mut buf = vec![0u8; 65536];
                    let mut iov = [IoSliceMut::new(&mut buf)];
                    let mut cmsg_buf = nix::cmsg_space!([RawFd; 64]);

                    // MSG_CMSG_CLOEXEC：收到的 fd 内核直接打上 close-on-exec，
                    // 否则 exec 出去的子进程会继承一堆别人给的 fd（显存/shm 被钉住）
                    let read_result = recvmsg::<UnixAddr>(
                        fd,
                        &mut iov,
                        Some(&mut cmsg_buf),
                        MsgFlags::MSG_CMSG_CLOEXEC,
                    );

                    match read_result {
                        Ok(msg) => {
                            let n = msg.bytes;
                            if n == 0 {
                                // 真正的 EOF
                                emit_event(&channel, &callback, "end", None, Vec::new());
                                break;
                            }

                            let mut fds = Vec::new();
                            for cmsg in msg.cmsgs() {
                                if let ControlMessageOwned::ScmRights(received_fds) = cmsg {
                                    fds.extend(received_fds);
                                }
                            }

                            emit_event(&channel, &callback, "data", Some(buf[..n].to_vec()), fds);
                        }
                        Err(Errno::EAGAIN) => {
                            // 非阻塞下 poll 说可读也可能已被别的读取者取走，继续等
                        }
                        Err(_) => {
                            // 读取失败，可能是连接关闭
                            emit_event(&channel, &callback, "end", None, Vec::new());
                            break;
                        }
                    }
                }

                if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    // 对端关闭但仍有缓冲数据时，先让下一轮把数据读完
                    let has_more_data = wants_read && pfd.revents & libc::POLLIN != 0;
                    if !has_more_data {
                        emit_event(&channel, &callback, "end", None, Vec::new());
                        break;
                    }
                }
            }
        });

        *self.thread_handle.borrow_mut() = Some(handle);
    }

    pub fn shutdown(&self) -> Result<(), io::Error> {
        let stream = self.stream.borrow();
        if let Some(stream) = stream.as_ref() {
            stream.shutdown(std::net::Shutdown::Write)?;
        }
        Ok(())
    }

    pub fn close(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.write_blocked.store(false, Ordering::Release);
        if let Some(handle) = self.thread_handle.borrow_mut().take() {
            let _ = handle.join();
        }
        if let Some((read_fd, write_fd)) = self.wake_pipe.borrow_mut().take() {
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
        }
        *self.stream.borrow_mut() = None;
        *self.fd.borrow_mut() = None;
    }
}

impl Drop for USocketWrap {
    fn drop(&mut self) {
        if let Some((read_fd, write_fd)) = self.wake_pipe.borrow_mut().take() {
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
        }
    }
}

// 唤醒用的 pipe，两端都设为非阻塞且 close-on-exec
fn make_wake_pipe() -> Option<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    for fd in fds {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
    }
    Some((fds[0], fds[1]))
}

fn drain_wake_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

// 向 JS 投递 socket 事件（data / end / drain）
fn emit_event(
    channel: &Channel,
    callback: &Arc<Mutex<Option<Root<JsFunction>>>>,
    event_name: &'static str,
    data: Option<Vec<u8>>,
    fds: Vec<RawFd>,
) {
    let callback = callback.clone();
    channel.send(move |mut cx| {
        let this = cx.undefined();
        let func = {
            let lock = callback.lock().unwrap();
            lock.as_ref().map(|cb| cb.to_inner(&mut cx))
        };
        if let Some(func) = func {
            let event = cx.string(event_name);

            let data_val = if let Some(data) = data {
                let mut result = JsBuffer::new(&mut cx, data.len())?;
                result.as_mut_slice(&mut cx).copy_from_slice(&data);
                result.as_value(&mut cx)
            } else {
                cx.null().upcast()
            };

            let fds_array = JsArray::new(&mut cx, fds.len());
            for (i, fd) in fds.iter().enumerate() {
                let fd_js = cx.number(*fd as f64);
                fds_array.set(&mut cx, i as u32, fd_js)?;
            }

            func.call(
                &mut cx,
                this,
                [event.upcast(), data_val, fds_array.upcast()],
            )?;
        }
        Ok(())
    });
}

// UServerWrap - 服务器 socket 包装器
pub struct UServerWrap {
    listener: RefCell<Option<UnixListener>>,
    fd: RefCell<Option<RawFd>>,
    paused: Arc<AtomicBool>,
    callback: Arc<Mutex<Option<Root<JsFunction>>>>,
    thread_handle: RefCell<Option<thread::JoinHandle<()>>>,
    stop_flag: Arc<AtomicBool>,
}

impl Finalize for UServerWrap {}

impl UServerWrap {
    pub fn new() -> Self {
        Self {
            listener: RefCell::new(None),
            fd: RefCell::new(None),
            paused: Arc::new(AtomicBool::new(true)),
            callback: Arc::new(Mutex::new(None)),
            thread_handle: RefCell::new(None),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn listen(&self, path: &str, backlog: i32) -> Result<RawFd, io::Error> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        let fd = listener.as_raw_fd();
        *self.fd.borrow_mut() = Some(fd);
        *self.listener.borrow_mut() = Some(listener);
        let _ = backlog;
        Ok(fd)
    }

    pub fn set_callback(&self, callback: Root<JsFunction>) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn start_accepting(&self, channel: Channel) {
        let paused = self.paused.clone();
        let callback = self.callback.clone();
        let stop = self.stop_flag.clone();
        let fd = *self.fd.borrow();

        if fd.is_none() {
            return;
        }

        let fd = fd.unwrap();

        let handle = thread::spawn(move || {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                if paused.load(Ordering::Relaxed) {
                    thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }

                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };

                let ret = unsafe { libc::poll(&mut pfd, 1, 100) };

                if ret > 0 && pfd.revents & libc::POLLIN != 0 {
                    let client_fd = unsafe {
                        let mut addr: libc::sockaddr_un = std::mem::zeroed();
                        let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
                        libc::accept(fd, &mut addr as *mut _ as *mut _, &mut len)
                    };

                    if client_fd >= 0 {
                        let callback_clone = callback.clone();
                        channel.send(move |mut cx| {
                            let this = cx.undefined();
                            let func = {
                                let lock = callback_clone.lock().unwrap();
                                lock.as_ref().map(|cb| cb.to_inner(&mut cx))
                            };
                            if let Some(func) = func {
                                let event = cx.string("accept");
                                let fd_val = cx.number(client_fd as f64);
                                func.call(&mut cx, this, [event.upcast(), fd_val.upcast()])?;
                            }
                            Ok(())
                        });
                    }
                }
            }
        });

        *self.thread_handle.borrow_mut() = Some(handle);
    }

    pub fn close(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread_handle.borrow_mut().take() {
            let _ = handle.join();
        }
        *self.listener.borrow_mut() = None;
        *self.fd.borrow_mut() = None;
    }
}

// Neon 导出函数
fn usocket_wrap_new(mut cx: FunctionContext) -> JsResult<JsValue> {
    let wrap = USocketWrap::new();
    let callback_arg = cx.argument_opt(0);
    if let Some(cb) = callback_arg {
        if let Ok(func) = cb.downcast::<JsFunction, _>(&mut cx) {
            wrap.set_callback(func.root(&mut cx));
        }
    }
    Ok(cx.boxed(wrap).upcast())
}

fn usocket_wrap_connect(mut cx: FunctionContext) -> JsResult<JsNumber> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let path = cx.argument::<JsString>(1)?.value(&mut cx);
    match usocket_wrap.connect(&path) {
        Ok(fd) => Ok(cx.number(fd as f64)),
        Err(e) => cx.throw_error(format!("Connect failed: {}", e)),
    }
}

fn usocket_wrap_get_pid(mut cx: FunctionContext) -> JsResult<JsNumber> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let fd = usocket_wrap.fd.borrow();
    if let Some(fd) = *fd {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let mut ucred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut ucred_len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;

            let res = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    &mut ucred as *mut _ as *mut libc::c_void,
                    &mut ucred_len,
                )
            };

            if res == 0 {
                Ok(cx.number(ucred.pid as f64))
            } else {
                cx.throw_error(format!(
                    "getsockopt failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut pid: libc::pid_t = 0;
            let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;

            let res = unsafe {
                libc::getsockopt(
                    fd,
                    0,
                    libc::LOCAL_PEERPID,
                    &mut pid as *mut _ as *mut libc::c_void,
                    &mut pid_len,
                )
            };

            if res == 0 {
                Ok(cx.number(pid as f64))
            } else {
                cx.throw_error(format!(
                    "getsockopt failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            cx.throw_error("get_pid not supported on this platform")
        }
    } else {
        cx.throw_error("Not connected")
    }
}

fn usocket_wrap_adopt(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let fd = cx.argument::<JsNumber>(1)?.value(&mut cx) as RawFd;
    match usocket_wrap.adopt(fd) {
        Ok(_) => Ok(cx.undefined()),
        Err(e) => cx.throw_error(format!("Adopt failed: {}", e)),
    }
}

fn usocket_wrap_set_callback(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let callback = cx.argument::<JsFunction>(1)?;
    usocket_wrap.set_callback(callback.root(&mut cx));
    Ok(cx.undefined())
}

fn usocket_wrap_write(mut cx: FunctionContext) -> JsResult<JsValue> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let data_opt = cx.argument_opt(1);
    let fds_opt = cx.argument_opt(2);

    let data_vec;
    let data_bytes = if let Some(data) = data_opt {
        if data.is_a::<JsBuffer, _>(&mut cx) {
            let buffer = data.downcast_or_throw::<JsBuffer, _>(&mut cx)?;
            data_vec = buffer.as_slice(&cx).to_vec();
            Some(data_vec.as_slice())
        } else {
            None
        }
    } else {
        None
    };

    let fds_vec;
    let fds_slice = if let Some(fds) = fds_opt {
        if fds.is_a::<JsArray, _>(&mut cx) {
            let array = fds.downcast_or_throw::<JsArray, _>(&mut cx)?;
            let mut vec = Vec::new();
            for i in 0..array.len(&mut cx) {
                let fd = array.get::<JsNumber, _, _>(&mut cx, i)?;
                vec.push(fd.value(&mut cx) as RawFd);
            }
            fds_vec = vec;
            Some(fds_vec.as_slice())
        } else {
            None
        }
    } else {
        None
    };

    match usocket_wrap.write(data_bytes, fds_slice) {
        Ok(n) => Ok(cx.number(n as f64).upcast()),
        Err(e) => Ok(cx.error(format!("Write failed: {}", e))?.upcast()),
    }
}

fn usocket_wrap_read(mut cx: FunctionContext) -> JsResult<JsObject> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let size = cx.argument::<JsNumber>(1)?.value(&mut cx) as usize;

    let mut buf = vec![0u8; size];
    match usocket_wrap.read_with_fds(&mut buf) {
        Ok((n, fds)) => {
            let data = if n > 0 {
                let mut result = JsBuffer::new(&mut cx, n)?;
                let slice = result.as_mut_slice(&mut cx);
                slice.copy_from_slice(&buf[..n]);
                result.as_value(&mut cx)
            } else {
                cx.null().upcast()
            };

            let fds_array = JsArray::new(&mut cx, fds.len());
            for (i, fd) in fds.iter().enumerate() {
                let fd_js = cx.number(*fd as f64);
                fds_array.set(&mut cx, i as u32, fd_js)?;
            }

            let obj = JsObject::new(&mut cx);
            obj.set(&mut cx, "data", data)?;
            obj.set(&mut cx, "fds", fds_array)?;
            Ok(obj)
        }
        Err(e) => cx.throw_error(format!("Read failed: {}", e)),
    }
}

fn usocket_wrap_resume(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    usocket_wrap.resume();
    Ok(cx.undefined())
}

fn usocket_wrap_pause(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    usocket_wrap.pause();
    Ok(cx.undefined())
}

fn usocket_wrap_start_polling(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    let channel = cx.channel();
    usocket_wrap.start_polling(channel);
    Ok(cx.undefined())
}

fn usocket_wrap_shutdown(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    match usocket_wrap.shutdown() {
        Ok(_) => Ok(cx.undefined()),
        Err(e) => cx.throw_error(format!("Shutdown failed: {}", e)),
    }
}

fn usocket_wrap_close(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let usocket_wrap = cx.argument::<JsBox<USocketWrap>>(0)?;
    usocket_wrap.close();
    Ok(cx.undefined())
}

fn userver_wrap_new(mut cx: FunctionContext) -> JsResult<JsValue> {
    let wrap = UServerWrap::new();
    let callback_arg = cx.argument_opt(0);
    if let Some(cb) = callback_arg {
        if let Ok(func) = cb.downcast::<JsFunction, _>(&mut cx) {
            wrap.set_callback(func.root(&mut cx));
        }
    }
    Ok(cx.boxed(wrap).upcast())
}

fn userver_wrap_set_callback(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    let callback = cx.argument::<JsFunction>(1)?;
    userver_wrap.set_callback(callback.root(&mut cx));
    Ok(cx.undefined())
}

fn userver_wrap_listen(mut cx: FunctionContext) -> JsResult<JsNumber> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    let path = cx.argument::<JsString>(1)?.value(&mut cx);
    let backlog = cx.argument::<JsNumber>(2)?.value(&mut cx) as i32;
    match userver_wrap.listen(&path, backlog) {
        Ok(fd) => Ok(cx.number(fd as f64)),
        Err(e) => cx.throw_error(format!("Listen failed: {}", e)),
    }
}

fn userver_wrap_resume(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    userver_wrap.resume();
    Ok(cx.undefined())
}

fn userver_wrap_pause(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    userver_wrap.pause();
    Ok(cx.undefined())
}

fn userver_wrap_start_accepting(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    let channel = cx.channel();
    userver_wrap.start_accepting(channel);
    Ok(cx.undefined())
}

fn userver_wrap_close(mut cx: FunctionContext) -> JsResult<JsUndefined> {
    let userver_wrap = cx.argument::<JsBox<UServerWrap>>(0)?;
    userver_wrap.close();
    Ok(cx.undefined())
}

#[neon::main]
fn main(mut cx: ModuleContext) -> NeonResult<()> {
    cx.export_function("USocketWrap", usocket_wrap_new)?;
    cx.export_function("USocketWrap_connect", usocket_wrap_connect)?;
    cx.export_function("USocketWrap_get_pid", usocket_wrap_get_pid)?;
    cx.export_function("USocketWrap_adopt", usocket_wrap_adopt)?;
    cx.export_function("USocketWrap_set_callback", usocket_wrap_set_callback)?;
    cx.export_function("USocketWrap_write", usocket_wrap_write)?;
    cx.export_function("USocketWrap_read", usocket_wrap_read)?;
    cx.export_function("USocketWrap_resume", usocket_wrap_resume)?;
    cx.export_function("USocketWrap_pause", usocket_wrap_pause)?;
    cx.export_function("USocketWrap_start_polling", usocket_wrap_start_polling)?;
    cx.export_function("USocketWrap_shutdown", usocket_wrap_shutdown)?;
    cx.export_function("USocketWrap_close", usocket_wrap_close)?;

    cx.export_function("UServerWrap", userver_wrap_new)?;
    cx.export_function("UServerWrap_set_callback", userver_wrap_set_callback)?;
    cx.export_function("UServerWrap_listen", userver_wrap_listen)?;
    cx.export_function("UServerWrap_resume", userver_wrap_resume)?;
    cx.export_function("UServerWrap_pause", userver_wrap_pause)?;
    cx.export_function("UServerWrap_start_accepting", userver_wrap_start_accepting)?;
    cx.export_function("UServerWrap_close", userver_wrap_close)?;

    Ok(())
}
