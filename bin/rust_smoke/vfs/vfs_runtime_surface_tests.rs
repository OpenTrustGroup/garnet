use fidl::endpoints::DiscoverableProtocolMarker;
use fidl_fuchsia_io as fio;
use fidl_test_placeholders as ftest;
use fuchsia_zircon::Status;
use futures::executor::block_on;
use futures::stream::StreamExt;
use std::any::Any;
use vfs::directory::entry::DirectoryEntry;
use vfs::directory::entry::EntryInfo;
use vfs::directory::entry_container::Directory;
use vfs::directory::helper::DirectlyMutable;
use vfs::file::vmo::asynchronous;
use vfs::path::Path;

#[test]
fn upstream_path_validation_matches_f6_surface() {
    let mut path = Path::validate_and_split("/alpha/beta").unwrap();

    assert_eq!(path.peek(), Some("alpha"));
    assert_eq!(path.next(), Some("alpha"));
    assert_eq!(path.peek(), Some("beta"));
    assert_eq!(path.as_ref(), "beta");

    assert_eq!(Path::validate_and_split("").unwrap_err(), Status::INVALID_ARGS);
    assert_eq!(Path::validate_and_split("alpha//beta").unwrap_err(), Status::INVALID_ARGS);
    assert_eq!(Path::validate_and_split("alpha/../beta").unwrap_err(), Status::INVALID_ARGS);
}

#[test]
fn upstream_tree_builder_constructs_directory_entries() {
    let mut tree = vfs::tree_builder::TreeBuilder::empty_dir();
    tree.add_entry(&["etc", "fstab"], asynchronous::read_only_static(b"/dev/fs /"))
        .unwrap();
    tree.add_entry("uname", asynchronous::read_only_static(b"Fuchsia"))
        .unwrap();

    let root = tree.build();
    let etc = root.get_entry("etc").unwrap();
    let uname = root.get_entry("uname").unwrap();

    assert_eq!(root.entry_info().type_(), fio::DIRENT_TYPE_DIRECTORY);
    assert_eq!(etc.entry_info().type_(), fio::DIRENT_TYPE_DIRECTORY);
    assert_eq!(uname.entry_info().type_(), fio::DIRENT_TYPE_FILE);
}

#[test]
fn upstream_immutable_directory_reports_dirents() {
    let root = vfs::directory::immutable::simple();
    root.add_entry("hello.txt", asynchronous::read_only_static(b"hello"))
        .unwrap();

    let (pos, sealed) = block_on(root.read_dirents(
        &vfs::directory::traversal_position::TraversalPosition::Start,
        CollectingSink::new(),
    ))
    .unwrap();

    assert_eq!(
        pos,
        vfs::directory::traversal_position::TraversalPosition::End
    );
    let entries = sealed.open().downcast::<CollectingSink>().unwrap();
    assert!(entries.names().contains(&"hello.txt".to_string()));
}

#[test]
fn upstream_vmo_file_initializes_fixed_capacity_vmo() {
    let init = asynchronous::simple_init_vmo_with_capacity(b"fxfs", 4096);
    let result = block_on(init()).unwrap();

    assert_eq!(result.size, 4);
    assert_eq!(result.capacity, 4096);
    assert_eq!(result.vmo.get_size().unwrap(), 4096);

    let mut bytes = [0u8; 4];
    result.vmo.read(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"fxfs");
}

#[test]
fn directory_and_file_requests_dispatch_through_2018_bridge() {
    let root = vfs::directory::immutable::simple();
    root.add_entry("hello.txt", asynchronous::read_only_static(b"hello from vfs"))
        .unwrap();

    vfs::directory::test_utils::run_server_client(fio::OPEN_RIGHT_READABLE, root, |root| {
        async move {
            let (status, entries) = root.read_dirents(4096).await.unwrap();
            assert_eq!(Status::from_raw(status), Status::OK);
            assert!(!entries.is_empty());

            let file: fio::FileProxy = vfs::test_utils::node::open_get_proxy::<fio::FileMarker>(
                &root,
                fio::OPEN_RIGHT_READABLE,
                0,
                "hello.txt",
            );
            let (status, contents) = file.read(64).await.unwrap();
            assert_eq!(Status::from_raw(status), Status::OK);
            assert_eq!(contents, b"hello from vfs");
        }
    });
}

#[test]
fn service_requests_dispatch_through_2018_bridge() {
    let root = vfs::directory::immutable::simple();
    root.add_entry(
        "echo",
        vfs::service::host(|mut requests: ftest::EchoRequestStream| async move {
            while let Some(request) = requests.next().await {
                match request.unwrap() {
                    ftest::EchoRequest::EchoString { value, responder } => {
                        responder.send(value.as_ref().map(|value| &**value)).unwrap();
                    }
                }
            }
        }),
    )
    .unwrap();

    vfs::directory::test_utils::run_server_client(
        fio::OPEN_RIGHT_READABLE | fio::OPEN_RIGHT_WRITABLE,
        root,
        |root| async move {
            let echo: ftest::EchoProxy =
                vfs::test_utils::node::open_get_proxy::<ftest::EchoMarker>(
                    &root,
                    fio::OPEN_RIGHT_READABLE | fio::OPEN_RIGHT_WRITABLE,
                    0,
                    "echo",
                );
            let response = echo.echo_string(Some("service dispatch")).await.unwrap();
            assert_eq!(response, Some("service dispatch".to_string()));
        },
    );
}

#[test]
fn connect_to_protocol_at_dir_svc_round_trips() {
    let svc = vfs::directory::immutable::simple();
    svc.add_entry(
        ftest::EchoMarker::PROTOCOL_NAME,
        vfs::service::host(|mut requests: ftest::EchoRequestStream| async move {
            while let Some(request) = requests.next().await {
                match request.unwrap() {
                    ftest::EchoRequest::EchoString { value, responder } => {
                        responder.send(value.as_ref().map(|value| &**value)).unwrap();
                    }
                }
            }
        }),
    )
    .unwrap();

    let root = vfs::directory::immutable::simple();
    root.add_entry("svc", svc).unwrap();

    vfs::directory::test_utils::run_server_client(
        fio::OPEN_RIGHT_READABLE | fio::OPEN_RIGHT_WRITABLE,
        root,
        |root| async move {
            let echo = fuchsia_component::client::connect_to_protocol_at_dir_svc::<
                ftest::EchoMarker,
            >(&root)
            .expect("connect to Echo service failed");
            let response = echo.echo_string(Some("connect dispatch")).await.unwrap();
            assert_eq!(response, Some("connect dispatch".to_string()));
        },
    );
}

#[derive(Debug)]
struct CollectingSink {
    entries: Vec<(u64, u8, String)>,
}

impl CollectingSink {
    fn new() -> Box<CollectingSink> {
        Box::new(CollectingSink { entries: Vec::new() })
    }

    fn names(&self) -> Vec<String> {
        self.entries.iter().map(|(_, _, name)| name.clone()).collect()
    }
}

impl vfs::directory::dirents_sink::Sink for CollectingSink {
    fn append(
        mut self: Box<Self>,
        entry: &EntryInfo,
        name: &str,
    ) -> vfs::directory::dirents_sink::AppendResult {
        self.entries.push((entry.inode(), entry.type_(), name.to_string()));
        vfs::directory::dirents_sink::AppendResult::Ok(self)
    }

    fn seal(self: Box<Self>) -> Box<dyn vfs::directory::dirents_sink::Sealed> {
        self
    }
}

impl vfs::directory::dirents_sink::Sealed for CollectingSink {
    fn open(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
