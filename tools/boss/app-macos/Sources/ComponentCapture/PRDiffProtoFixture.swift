import Foundation
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
#endif

/// Protocol Buffers sources for the `pr-diff` capture states.
enum ProtoFixture {
    static let boardService = """
        syntax = "proto3";

        package boss.board.v1;

        import "google/protobuf/timestamp.proto";

        // Reads and updates the work board.
        service BoardService {
          rpc GetBoard(GetBoardRequest) returns (Board);
          rpc WatchBoard(WatchBoardRequest) returns (stream BoardEvent);
        }

        enum Column {
          COLUMN_UNSPECIFIED = 0;
          COLUMN_DOING = 1;
        }

        message Board {
          string id = 1;
          repeated Card cards = 2;
          map<string, int32> counts = 3;
          oneof owner {
            string user = 4;
            uint64 team = 5;
          }
          google.protobuf.Timestamp updated_at = 6;
        }

        """

    static let cardBase = """
        syntax = "proto3";

        package boss.board.v1;

        /* Everything a client shows for one card. */
        message Card {
          string id = 1;
          string title = 2;
          int32 priority = 3;
          bool archived = 4;
        }

        """

    static let cardHead = cardBase.replacingOccurrences(
        of: "  int32 priority = 3;\n",
        with: "  int64 priority = 3 [deprecated = true];\n  repeated string labels = 5;\n")

    static let cardPatch = """
        @@ -6,6 +6,7 @@
         message Card {
           string id = 1;
           string title = 2;
        -  int32 priority = 3;
        +  int64 priority = 3 [deprecated = true];
        +  repeated string labels = 5;
           bool archived = 4;
         }

        """

    /// Hunks begin inside a message, nested enum, RPC body, and service.
    static let partialPatch = """
        @@ -8,3 +8,4 @@
           string title = 2;
        -  int32 priority = 3;
        +  int64 priority = 3 [deprecated = true];
        +  repeated string labels = 5;
           bool archived = 4;
        @@ -20,4 +21,5 @@ enum Status {
           STATUS_UNKNOWN = 0;
        +  STATUS_READY = 1;
          }
          string title = 2;
         }
        @@ -30,4 +32,5 @@ rpc GetCard(GetCardRequest) returns (Card) {
           option deprecated = true;
          }
        +  rpc ListCards(ListCardsRequest) returns (Card);
          rpc WatchCards(ListCardsRequest) returns (stream Card);
         }
        @@ -40,3 +43,4 @@ service CardService {
           // Reads one card.
           rpc GetCard(GetCardRequest) returns (Card);
        +  rpc WatchCards(ListCardsRequest) returns (stream Card);
         }

        """
}

#if canImport(DiffViewer)
struct ProtoFixtureContents: DiffContentProvider {
    func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        DiffFileContents(old: Data(ProtoFixture.cardBase.utf8), new: Data(ProtoFixture.cardHead.utf8))
    }
}
#endif
