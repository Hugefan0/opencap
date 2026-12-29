// Test peer only: an opendnp3 3.1.2 (Apache-2.0) outstation that the opentag DNP3 driver's tests drive over
// stdin. Built by build.sh next to this file; never part of opentag.
//
//   dnp3-peer <port> <outstation address> <master address> <event buffer size> <max fragment size>
//
// It prints "ready", then reads one command per line and answers "ok":
//   bi|dbi|bo|ai|ao|cnt <index> <value> <flags> <time ms> [unsync]
//   freeze <index>
//   report            -> "controls <n> writes <n>" (every command request and every write it was asked for)
//   quit
#include <opendnp3/DNP3Manager.h>
#include <opendnp3/outstation/DefaultOutstationApplication.h>
#include <opendnp3/outstation/UpdateBuilder.h>

#include <atomic>
#include <cstdlib>
#include <exception>
#include <iostream>
#include <memory>
#include <sstream>
#include <string>

using namespace opendnp3;

static std::atomic<int> controls{0};
static std::atomic<int> writes{0};

class Commands final : public ICommandHandler
{
    CommandStatus no()
    {
        ++controls;
        return CommandStatus::NOT_SUPPORTED;
    }

public:
    void Begin() override {}
    void End() override {}
    CommandStatus Select(const ControlRelayOutputBlock&, uint16_t) override { return no(); }
    CommandStatus Operate(const ControlRelayOutputBlock&, uint16_t, IUpdateHandler&, OperateType) override { return no(); }
    CommandStatus Select(const AnalogOutputInt16&, uint16_t) override { return no(); }
    CommandStatus Operate(const AnalogOutputInt16&, uint16_t, IUpdateHandler&, OperateType) override { return no(); }
    CommandStatus Select(const AnalogOutputInt32&, uint16_t) override { return no(); }
    CommandStatus Operate(const AnalogOutputInt32&, uint16_t, IUpdateHandler&, OperateType) override { return no(); }
    CommandStatus Select(const AnalogOutputFloat32&, uint16_t) override { return no(); }
    CommandStatus Operate(const AnalogOutputFloat32&, uint16_t, IUpdateHandler&, OperateType) override { return no(); }
    CommandStatus Select(const AnalogOutputDouble64&, uint16_t) override { return no(); }
    CommandStatus Operate(const AnalogOutputDouble64&, uint16_t, IUpdateHandler&, OperateType) override { return no(); }
};

class Application final : public IOutstationApplication
{
public:
    bool SupportsWriteAbsoluteTime() override { return true; }
    bool WriteAbsoluteTime(const UTCTimestamp&) override
    {
        ++writes;
        return false;
    }
    bool SupportsAssignClass() override { return true; }
    void RecordClassAssignment(AssignClassType, PointClass, uint16_t, uint16_t) override { ++writes; }
    RestartMode ColdRestartSupport() const override { return RestartMode::SUPPORTED_DELAY_COARSE; }
    RestartMode WarmRestartSupport() const override { return RestartMode::SUPPORTED_DELAY_COARSE; }
    uint16_t ColdRestart() override
    {
        ++writes;
        return 1;
    }
    uint16_t WarmRestart() override
    {
        ++writes;
        return 1;
    }
    // the time opendnp3 stamps on frozen counters: a fixed one, so that vectors and tests can expect it
    DNPTime Now() override { return DNPTime(1700000000000ULL); }
};

// Eight points of every type, each index in its own static and event variation.
static DatabaseConfig database()
{
    DatabaseConfig c(8);
    c.binary_input[3].evariation = EventBinaryVariation::Group2Var3;
    c.binary_input[4].svariation = StaticBinaryVariation::Group1Var1;
    c.binary_input[5].svariation = StaticBinaryVariation::Group1Var1;
    for (uint16_t i = 0; i < 8; ++i)
    {
        if (i != 3)
            c.binary_input[i].evariation = EventBinaryVariation::Group2Var2;
        c.double_binary[i].evariation = i == 3 ? EventDoubleBinaryVariation::Group4Var3 : EventDoubleBinaryVariation::Group4Var2;
        c.analog_input[i].clazz = PointClass::Class2;
        c.counter[i].clazz = PointClass::Class3;
        c.binary_output_status[i].evariation = EventBinaryOutputStatusVariation::Group11Var2;
    }
    const StaticAnalogVariation ais[8]
        = {StaticAnalogVariation::Group30Var1, StaticAnalogVariation::Group30Var5, StaticAnalogVariation::Group30Var6,
           StaticAnalogVariation::Group30Var2, StaticAnalogVariation::Group30Var3, StaticAnalogVariation::Group30Var4,
           StaticAnalogVariation::Group30Var1, StaticAnalogVariation::Group30Var5};
    const EventAnalogVariation aie[8]
        = {EventAnalogVariation::Group32Var1, EventAnalogVariation::Group32Var7, EventAnalogVariation::Group32Var8,
           EventAnalogVariation::Group32Var4, EventAnalogVariation::Group32Var3, EventAnalogVariation::Group32Var2,
           EventAnalogVariation::Group32Var5, EventAnalogVariation::Group32Var6};
    const StaticCounterVariation cs[4] = {StaticCounterVariation::Group20Var1, StaticCounterVariation::Group20Var2,
                                          StaticCounterVariation::Group20Var5, StaticCounterVariation::Group20Var6};
    const EventCounterVariation ce[4] = {EventCounterVariation::Group22Var5, EventCounterVariation::Group22Var6,
                                         EventCounterVariation::Group22Var1, EventCounterVariation::Group22Var2};
    const StaticFrozenCounterVariation fs[6]
        = {StaticFrozenCounterVariation::Group21Var1, StaticFrozenCounterVariation::Group21Var2,
           StaticFrozenCounterVariation::Group21Var5, StaticFrozenCounterVariation::Group21Var6,
           StaticFrozenCounterVariation::Group21Var9, StaticFrozenCounterVariation::Group21Var10};
    const EventFrozenCounterVariation fe[4]
        = {EventFrozenCounterVariation::Group23Var5, EventFrozenCounterVariation::Group23Var6,
           EventFrozenCounterVariation::Group23Var1, EventFrozenCounterVariation::Group23Var2};
    const StaticAnalogOutputStatusVariation os[4]
        = {StaticAnalogOutputStatusVariation::Group40Var1, StaticAnalogOutputStatusVariation::Group40Var2,
           StaticAnalogOutputStatusVariation::Group40Var3, StaticAnalogOutputStatusVariation::Group40Var4};
    const EventAnalogOutputStatusVariation oe[8]
        = {EventAnalogOutputStatusVariation::Group42Var3, EventAnalogOutputStatusVariation::Group42Var4,
           EventAnalogOutputStatusVariation::Group42Var7, EventAnalogOutputStatusVariation::Group42Var8,
           EventAnalogOutputStatusVariation::Group42Var1, EventAnalogOutputStatusVariation::Group42Var2,
           EventAnalogOutputStatusVariation::Group42Var5, EventAnalogOutputStatusVariation::Group42Var6};
    for (uint16_t i = 0; i < 8; ++i)
    {
        c.analog_input[i].svariation = ais[i];
        c.analog_input[i].evariation = aie[i];
        c.counter[i].svariation = cs[i % 4];
        c.counter[i].evariation = ce[i % 4];
        c.frozen_counter[i].svariation = fs[i % 6];
        c.frozen_counter[i].evariation = fe[i % 4];
        c.analog_output_status[i].svariation = os[i % 4];
        c.analog_output_status[i].evariation = oe[i];
    }
    return c;
}

int main(int argc, char* argv[])
{
    const std::string transport = argc == 8 ? argv[6] : "tcp";
    if ((argc != 6 && argc != 8) || (transport != "tcp" && transport != "udp" && transport != "serial"))
    {
        std::cerr << "usage: dnp3-peer <port> <outstation> <master> <event buffer> <max fragment>"
                     " [udp <port of the master> | serial <device>]\n";
        return 2;
    }
    const auto port = static_cast<uint16_t>(std::atoi(argv[1]));
    DNP3Manager manager(1);
    // opendnp3 binds in AddTCPServer and throws when the port is taken: say so on stderr and exit 3, so the test
    // that started this peer on a port it had only probed can try another one
    std::shared_ptr<IChannel> channel;
    try
    {
        if (transport == "udp")
        {
            channel = manager.AddUDPChannel("peer", levels::NOTHING, ChannelRetry::Default(),
                                            IPEndpoint("127.0.0.1", port),
                                            IPEndpoint("127.0.0.1", static_cast<uint16_t>(std::atoi(argv[7]))), nullptr);
        }
        else if (transport == "serial")
        {
            SerialSettings settings;
            settings.deviceName = argv[7];
            settings.baud = 19200;
            channel = manager.AddSerial("peer", levels::NOTHING, ChannelRetry::Default(), settings, nullptr);
        }
        else
        {
            channel = manager.AddTCPServer("peer", levels::NOTHING, ServerAcceptMode::CloseExisting,
                                           IPEndpoint("127.0.0.1", port), nullptr);
        }
    }
    catch (const std::exception& e)
    {
        std::cerr << "cannot listen on 127.0.0.1:" << port << ": " << e.what() << std::endl;
        return 3;
    }
    catch (...)
    {
        std::cerr << "cannot listen on 127.0.0.1:" << port << ": unknown error" << std::endl;
        return 3;
    }
    OutstationStackConfig config(database());
    config.outstation.eventBufferConfig = EventBufferConfig::AllTypes(static_cast<uint16_t>(std::atoi(argv[4])));
    config.outstation.params.allowUnsolicited = true;
    config.outstation.params.unsolConfirmTimeout = TimeDuration::Seconds(1);
    config.outstation.params.maxTxFragSize = static_cast<uint32_t>(std::atoi(argv[5]));
    config.link.LocalAddr = static_cast<uint16_t>(std::atoi(argv[2]));
    config.link.RemoteAddr = static_cast<uint16_t>(std::atoi(argv[3]));
    config.link.KeepAliveTimeout = TimeDuration::Seconds(2);
    auto outstation = channel->AddOutstation("outstation", std::make_shared<Commands>(),
                                             std::make_shared<Application>(), config);
    outstation->Enable();
    std::cout << "ready" << std::endl;

    std::string line;
    while (std::getline(std::cin, line))
    {
        std::istringstream in(line);
        std::string what;
        in >> what;
        if (what == "quit")
            break;
        if (what == "report")
        {
            std::cout << "controls " << controls.load() << " writes " << writes.load() << std::endl;
            continue;
        }
        UpdateBuilder b;
        int index = 0;
        in >> index;
        const auto i = static_cast<uint16_t>(index);
        if (what == "freeze")
        {
            b.FreezeCounter(i, false);
        }
        else
        {
            double value = 0;
            int flags = 1;
            long long ms = 0;
            std::string quality;
            in >> value >> flags >> ms >> quality;
            const DNPTime time(static_cast<uint64_t>(ms), quality == "unsync" ? TimestampQuality::UNSYNCHRONIZED
                                                                              : TimestampQuality::SYNCHRONIZED);
            const Flags f(static_cast<uint8_t>(flags));
            if (what == "bi")
                b.Update(Binary(value != 0, f, time), i);
            else if (what == "dbi")
                b.Update(DoubleBitBinary(static_cast<DoubleBit>(static_cast<int>(value)), f, time), i);
            else if (what == "bo")
                b.Update(BinaryOutputStatus(value != 0, f, time), i);
            else if (what == "ai")
                b.Update(Analog(value, f, time), i);
            else if (what == "ao")
                b.Update(AnalogOutputStatus(value, f, time), i);
            else if (what == "cnt")
                b.Update(Counter(static_cast<uint32_t>(value), f, time), i);
            else
            {
                std::cout << "unknown " << what << std::endl;
                continue;
            }
        }
        outstation->Apply(b.Build());
        std::cout << "ok" << std::endl;
    }
    manager.Shutdown();
    return 0;
}
