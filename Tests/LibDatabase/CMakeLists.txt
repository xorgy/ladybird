ladybird_test_suite(LibDatabase)

set(TEST_SOURCES
    TestDatabase.cpp
    TestLocks.cpp
    TestMigrations.cpp
    TestWorker.cpp
)

target_sources(TestLibDatabase PRIVATE ${TEST_SOURCES})
target_link_libraries(TestLibDatabase PRIVATE LibCore LibDatabase LibFileSystem LibThreading)

# TestLocks.cpp puts a file system of its own under SQLite.
if (TARGET SQLite3::SQLite3)
    target_link_libraries(TestLibDatabase PRIVATE SQLite3::SQLite3)
else()
    target_link_libraries(TestLibDatabase PRIVATE SQLite::SQLite3)
endif()
