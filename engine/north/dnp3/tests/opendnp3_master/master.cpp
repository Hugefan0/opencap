// Test peer only: an opendnp3 3.1.2 (Apache-2.0) MASTER that the opencap DNP3 outstation's tests drive over stdin. Built
// by build.sh next to this file from the same pinned sources as the outstation peer of the driver's tests
// (drivers/dnp3/tests/opendnp3_peer); never part of opencap.
//
//   dnp3-master <port> <outstation address> <master address> [defaults|quiet]
//
// "defaults" keeps opendnp3's own master settings (it disables unsolicited reporting at start, polls class 1, 2, 3 and 0,
// writes IIN1.7 to 0 and asks to enable unsolicited reporting). "quiet" (the default) sends none of the unsolicited
// requests, so that a test sees only what it asks for.
//
// The internal indications the master sees are printed as "iin <IIN1 hex> <IIN2 hex>" whenever they change, and each task it
// completes as "task <type> <result>".
//
// Every measurement the master receives, from its own start-up tasks or from a command, is printed as one line
//   <type> <index> <value> <flags hex> <time ms> <time quality> <group variation> <event 0|1>
// with type bi, ai, cnt, fcnt, dbi, bo or ao. It prints "ready" just before it enables the master, then reads one command per
// line, prints its lines, and ends the command with a line starting with "done":
//   wait-open                      block until the TCP connection is up (done open|timeout)
//   integrity                      class 1 2 3 0
//   events                         class 1 2 3
//   class <1|2|3|0>                one class
//   range <group> <variation> <start> <stop>
//   all <group> <variation>
//   crob <index>                   SELECT and OPERATE a control relay output block (latch on)
//   direct <index>                 DIRECT_OPERATE a CROB
//   aout <index> <value>           DIRECT_OPERATE an analog output (double)
//   freeze                         IMMED_FREEZE of all counters (g20)
//   restart cold|warm
//   delay                          DELAY_MEASURE
//   unsol                          ENABLE_UNSOLICITED, classes 1 2 3
//   disable-unsol                  DISABLE_UNSOLICITED, classes 1 2 3
//   quit
#include <opendnp3/ConsoleLogger.h>
#include <opendnp3/DNP3Manager.h>
#include <opendnp3/channel/IChannelListener.h>
#include <opendnp3/logging/LogLevels.h>
#include <opendnp3/master/IMasterApplication.h>
#include <opendnp3/master/ISOEHandler.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdlib>
#include <exception>
#include <future>
#include <iostream>
#include <memory>
#include <mutex>
#include <sstream>
#include <string>

using namespace opendnp3;

static std::mutex out_mutex;

static void say(const std::string& line)
{
    std::lock_guard<std::mutex> lock(out_mutex);
    std::cout << line << std::endl;
}

static std::string hex8(uint8_t v)
{
    char buf[8];
    snprintf(buf, sizeof buf, "0x%02X", v);
    return buf;
}

static int show(DoubleBit v)
{
    return static_cast<int>(v);
}

template<class T> static T show(T v)
{
    return v;
}

template<class T> static void print_values(const char* type, const HeaderInfo& info, const ICollection<Indexed<T>>& values)
{
    values.ForeachItem([&](const Indexed<T>& pair) {
        std::ostringstream s;
        s << type << " " << pair.index << " " << show(pair.value.value) << " " << hex8(pair.value.flags.value) << " "
          << pair.value.time.value << " " << static_cast<int>(pair.value.time.quality) << " "
          << GroupVariationSpec::to_string(info.gv) << " " << (info.isEventVariation ? 1 : 0);
        say(s.str());
    });
}

class Printer final : public ISOEHandler
{
public:
    void BeginFragment(const ResponseInfo& info) override
    {
        say(std::string("fragment ") + (info.fir ? "fir " : "") + (info.fin ? "fin " : "") + (info.unsolicited ? "unsolicited" : "solicited"));
    }
    void EndFragment(const ResponseInfo&) override {}
    void Process(const HeaderInfo& i, const ICollection<Indexed<Binary>>& v) override { print_values("bi", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<DoubleBitBinary>>& v) override { print_values("dbi", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<Analog>>& v) override { print_values("ai", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<Counter>>& v) override { print_values("cnt", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<FrozenCounter>>& v) override { print_values("fcnt", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<BinaryOutputStatus>>& v) override { print_values("bo", i, v); }
    void Process(const HeaderInfo& i, const ICollection<Indexed<AnalogOutputStatus>>& v) override { print_values("ao", i, v); }
    void Process(const HeaderInfo&, const ICollection<Indexed<OctetString>>&) override {}
    void Process(const HeaderInfo&, const ICollection<Indexed<TimeAndInterval>>&) override {}
    void Process(const HeaderInfo&, const ICollection<Indexed<BinaryCommandEvent>>&) override {}
    void Process(const HeaderInfo&, const ICollection<Indexed<AnalogCommandEvent>>&) override {}
    void Process(const HeaderInfo&, const ICollection<DNPTime>&) override {}
};

// What the master learns besides data: the internal indications of every response ("iin <IIN1 hex> <IIN2 hex>", printed
// when they change) and the end of each of its tasks ("task <type> <result>"), its own start-up tasks included.
class Application final : public IMasterApplication
{
public:
    void OnReceiveIIN(const IINField& iin) override
    {
        std::lock_guard<std::mutex> lock(m);
        if (!seen || iin.LSB != lsb || iin.MSB != msb)
        {
            seen = true;
            lsb = iin.LSB;
            msb = iin.MSB;
            say("iin " + hex8(lsb) + " " + hex8(msb));
        }
    }
    void OnTaskComplete(const TaskInfo& info) override
    {
        say(std::string("task ") + MasterTaskTypeSpec::to_string(info.type) + " " + TaskCompletionSpec::to_string(info.result));
    }
    UTCTimestamp Now() override
    {
        // the master never sets a clock here; a real one so that its time bookkeeping is sane
        return UTCTimestamp(static_cast<uint64_t>(
            std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count()));
    }

private:
    std::mutex m;
    bool seen = false;
    uint8_t lsb = 0, msb = 0;
};

// "done <task completion>" when the task ends
class Done final : public ITaskCallback
{
public:
    explicit Done(std::promise<TaskCompletion>& p) : promise(p) {}
    void OnStart() override {}
    void OnComplete(TaskCompletion result) override
    {
        if (!set.exchange(true))
            promise.set_value(result);
    }
    void OnDestroyed() override
    {
        if (!set.exchange(true))
            promise.set_value(TaskCompletion::FAILURE_NO_COMMS);
    }

private:
    std::promise<TaskCompletion>& promise;
    std::atomic<bool> set{false};
};

class Listener final : public IChannelListener
{
public:
    void OnStateChange(ChannelState state) override
    {
        {
            std::lock_guard<std::mutex> lock(m);
            open = state == ChannelState::OPEN;
        }
        cv.notify_all();
    }
    bool wait_open(std::chrono::seconds limit)
    {
        std::unique_lock<std::mutex> lock(m);
        return cv.wait_for(lock, limit, [&] { return open; });
    }

private:
    std::mutex m;
    std::condition_variable cv;
    bool open = false;
};

static void finish(std::future<TaskCompletion>& f)
{
    if (f.wait_for(std::chrono::seconds(15)) != std::future_status::ready)
    {
        say("done timeout");
        return;
    }
    say(std::string("done ") + TaskCompletionSpec::to_string(f.get()));
}

static void finish_command(std::promise<std::string>& p)
{
    auto f = p.get_future();
    if (f.wait_for(std::chrono::seconds(15)) != std::future_status::ready)
    {
        say("done timeout");
        return;
    }
    say("done " + f.get());
}

static CommandResultCallbackT command_callback(std::promise<std::string>& p)
{
    return [&p](const ICommandTaskResult& result) {
        std::ostringstream s;
        s << TaskCompletionSpec::to_string(result.summary);
        result.ForeachItem([&](const CommandPointResult& r) {
            s << " index=" << r.index << " state=" << CommandPointStateSpec::to_string(r.state)
              << " status=" << CommandStatusSpec::to_string(r.status);
        });
        p.set_value(s.str());
    };
}

int main(int argc, char* argv[])
{
    if (argc < 4)
    {
        std::cerr << "usage: dnp3-master <port> <outstation> <master> [defaults|quiet]\n";
        return 2;
    }
    const auto port = static_cast<uint16_t>(std::atoi(argv[1]));
    const bool defaults = argc > 4 && std::string(argv[4]) == "defaults";
    DNP3Manager manager(1);
    auto listener = std::make_shared<Listener>();
    std::shared_ptr<IChannel> channel;
    try
    {
        channel = manager.AddTCPClient("master-channel", levels::NOTHING, ChannelRetry::Default(),
                                       {IPEndpoint("127.0.0.1", port)}, "127.0.0.1", listener);
    }
    catch (const std::exception& e)
    {
        std::cerr << "cannot create the channel: " << e.what() << std::endl;
        return 3;
    }
    MasterStackConfig config;
    config.master.responseTimeout = TimeDuration::Seconds(5);
    config.master.taskRetryPeriod = TimeDuration::Seconds(1);
    if (!defaults)
    {
        config.master.disableUnsolOnStartup = false;
        config.master.unsolClassMask = ClassField::None();
        config.master.startupIntegrityClassMask = ClassField::None();
    }
    config.link.LocalAddr = static_cast<uint16_t>(std::atoi(argv[3]));
    config.link.RemoteAddr = static_cast<uint16_t>(std::atoi(argv[2]));
    auto printer = std::make_shared<Printer>();
    auto master = channel->AddMaster("master", printer, std::make_shared<Application>(), config);
    say("ready"); // before the master starts: its start-up tasks print as they go, after this line
    master->Enable();

    std::string line;
    while (std::getline(std::cin, line))
    {
        std::istringstream in(line);
        std::string what;
        in >> what;
        if (what == "quit")
            break;
        std::promise<TaskCompletion> task;
        auto future = task.get_future();
        auto cb = TaskConfig::With(std::make_shared<Done>(task));
        std::promise<std::string> command;
        if (what == "wait-open")
            say(listener->wait_open(std::chrono::seconds(15)) ? "done open" : "done timeout");
        else if (what == "integrity")
        {
            master->ScanClasses(ClassField::AllClasses(), printer, cb);
            finish(future);
        }
        else if (what == "events")
        {
            master->ScanClasses(ClassField::AllEventClasses(), printer, cb);
            finish(future);
        }
        else if (what == "class")
        {
            int c = 0;
            in >> c;
            const uint8_t bit = c == 1 ? ClassField::CLASS_1 : c == 2 ? ClassField::CLASS_2 : c == 3 ? ClassField::CLASS_3 : ClassField::CLASS_0;
            master->ScanClasses(ClassField(bit), printer, cb);
            finish(future);
        }
        else if (what == "range")
        {
            int g = 0, v = 0, a = 0, b = 0;
            in >> g >> v >> a >> b;
            master->ScanRange(GroupVariationID(static_cast<uint8_t>(g), static_cast<uint8_t>(v)), static_cast<uint16_t>(a),
                              static_cast<uint16_t>(b), printer, cb);
            finish(future);
        }
        else if (what == "all")
        {
            int g = 0, v = 0;
            in >> g >> v;
            master->ScanAllObjects(GroupVariationID(static_cast<uint8_t>(g), static_cast<uint8_t>(v)), printer, cb);
            finish(future);
        }
        else if (what == "crob")
        {
            int i = 0;
            in >> i;
            master->SelectAndOperate(ControlRelayOutputBlock(OperationType::LATCH_ON), static_cast<uint16_t>(i),
                                     command_callback(command));
            finish_command(command);
        }
        else if (what == "direct")
        {
            int i = 0;
            in >> i;
            master->DirectOperate(ControlRelayOutputBlock(OperationType::LATCH_ON), static_cast<uint16_t>(i),
                                  command_callback(command));
            finish_command(command);
        }
        else if (what == "aout")
        {
            int i = 0;
            double value = 0;
            in >> i >> value;
            master->DirectOperate(AnalogOutputDouble64(value), static_cast<uint16_t>(i), command_callback(command));
            finish_command(command);
        }
        else if (what == "freeze")
        {
            master->PerformFunction("freeze", FunctionCode::IMMED_FREEZE, {Header::AllObjects(20, 0)}, cb);
            finish(future);
        }
        else if (what == "restart")
        {
            std::string kind;
            in >> kind;
            master->Restart(kind == "warm" ? RestartType::WARM : RestartType::COLD,
                            [&command](const RestartOperationResult& r) {
                                command.set_value(TaskCompletionSpec::to_string(r.summary));
                            },
                            cb);
            finish_command(command);
        }
        else if (what == "delay")
        {
            master->PerformFunction("delay", FunctionCode::DELAY_MEASURE, {}, cb);
            finish(future);
        }
        else if (what == "unsol" || what == "disable-unsol")
        {
            master->PerformFunction(what, what == "unsol" ? FunctionCode::ENABLE_UNSOLICITED : FunctionCode::DISABLE_UNSOLICITED,
                                    {Header::AllObjects(60, 2), Header::AllObjects(60, 3), Header::AllObjects(60, 4)}, cb);
            finish(future);
        }
        else
            say("done unknown command " + what);
    }
    manager.Shutdown();
    return 0;
}
