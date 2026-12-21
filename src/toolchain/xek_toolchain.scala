                                                                                                  /*
┏━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┓
┃                                                                                                  ┃
┃                                 ╭───╮ ╭───╮╭────────╮╭───╮ ╭───╮                                 ┃
┃                                 │   ╰─╯   ││   ╭─╮  ││   ╰─╯   │                                 ┃
┃                                 ╰──╮   ╭──╯│   ╰─╯  ││      ╭──╯                                 ┃
┃                                 ╭──╯   ╰──╮│   ╭────╯│      ╰──╮                                 ┃
┃                                 │   ╭─╮   ││   ╰────╮│   ╭─╮   │                                 ┃
┃                                 ╰───╯ ╰───╯╰────────╯╰───╯ ╰───╯                                 ┃
┃                                                                                                  ┃
┃    Cross-platform Executable Kit, version ${VERSION}.                                            ┃
┃    © Copyright 2021-26 Jon Pretty, Propensive OÜ.                                                ┃
┃                                                                                                  ┃
┃    The primary distribution site is:                                                             ┃
┃                                                                                                  ┃
┃        https://github.com/propensive/xek/                                                        ┃
┃                                                                                                  ┃
┃    Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file     ┃
┃    except in compliance with the License. You may obtain a copy of the License at                ┃
┃                                                                                                  ┃
┃        https://www.apache.org/licenses/LICENSE-2.0                                               ┃
┃                                                                                                  ┃
┃    Unless required by applicable law or agreed to in writing,  software distributed under the    ┃
┃    License is distributed on an "AS IS" BASIS,  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND,    ┃
┃    either express or implied. See the License for the specific language governing permissions    ┃
┃    and limitations under the License.                                                            ┃
┃                                                                                                  ┃
┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛
                                                                                                  */
package xek

import ambience.*
import anthology.*
import anticipation.*
import denominative.nil
import contingency.*
import distillate.*
import fulminate.*
import galilei.*
import gossamer.*
import parasite.*
import prepositional.*
import rudiments.*
import serpentine.*
import vacuous.*
import murmuration.to
import anthology.Toolchain.Edge

import errorDiagnostics.emptyDiagnostics
import rudiments.sortingAlgorithms.timsort

object executableOptions:
  private def xek(edit: ExecutableConfiguration => ExecutableConfiguration): Toolchain.Setting =
    Toolchain.Setting[ExecutableConfiguration](_.isInstanceOf[Executable])(edit)

  // The distributable's basename within the output directory.
  def name(name: Text): Toolchain.Setting = xek(_.copy(name = name))

  // Adds a target platform label (e.g. `linux-x64`); with none, every platform the client
  // source names is targeted.
  def target(label: Text): Toolchain.Setting = xek: config => config.copy(targets = label :: config.targets)

  object client:
    // The published `client-<version>` release, verified against its committed manifest.
    def standard: Toolchain.Setting = xek(_.copy(client = Packaging.ClientSource.standard))

    // A local directory of prebuilt stubs (e.g. the output of `make client-build`).
    def local(directory: Path on Linux): Toolchain.Setting =
      xek(_.copy(client = Packaging.ClientSource.Local(directory)))

    def remote(baseUrl: Text, hashes: Map[Text, Text]): Toolchain.Setting =
      xek(_.copy(client = Packaging.ClientSource.Remote(baseUrl, hashes)))

  def java(minimum: Int, preferred: Int): Toolchain.Setting =
    xek: config =>
      config.copy(java = config.java.copy(minimum = minimum, preferred = preferred))

  object bundle:
    def jre: Toolchain.Setting = xek: config =>
      config.copy(java = config.java.copy(bundle = Packaging.Bundle.Jre))

    def jdk: Toolchain.Setting = xek: config =>
      config.copy(java = config.java.copy(bundle = Packaging.Bundle.Jdk))

  def signing
    ( publicKey:      Optional[Path on Linux] = Unset,
      recoveryKey:    Optional[Path on Linux] = Unset,
      allowDowngrade: Boolean                 = false )
  :   Toolchain.Setting =

    xek(_.copy(signing = Packaging.Signing(publicKey, recoveryKey, allowDowngrade)))

  // The application's identifier, like `propensive/fume`, which a self-upgrade must match; a
  // release key needs one.
  def appId(id: Text): Toolchain.Setting = xek(_.copy(appId = id))

  def buildId(id: Long): Toolchain.Setting = xek(_.copy(buildId = id))

// The xek packaging edges of a toolchain: `Artifact.Jar` to each delivery mode's bundle, all a thin
// facade over `xek.Packager` — which patches ethereal's reusable client stubs, appends
// the JAR, and wraps the result in a polyglot script where the delivery calls for one.
object executableEdges:
  def apply(): List[Edge] =
    List
      ( edge(Packaging.Delivery.EmbedAll),
        edge(Packaging.Delivery.Download),
        edge(Packaging.Delivery.Native) )

  private def edge(delivery: Packaging.Delivery): Edge =
    Edge(Artifact.Jar, Executable(delivery), ExecutableTool(delivery))

  private case class ExecutableTool(delivery: Packaging.Delivery) extends Toolchain.Tool:
    type Settings = ExecutableConfiguration

    def name: Text = Executable(delivery).id
    def initial: ExecutableConfiguration = ExecutableConfiguration()

    def run
      ( settings:    ExecutableConfiguration,
        input:       Deliverable,
        entryPoints: List[EntryPoint],
        out:         Path on Local )
      ( using Monitor, System, WorkingDirectory )
      ( using Tactic[Link.Error], Link.Event is Loggable )
    :   Deliverable =

      // The packager's paths are those of a Unix host; an Anthology tool's are of whichever
      // host it runs on, so each crosses by its text.
      val jar: Path on Linux = unsafely(input.product(Executable(delivery)).encode.as[Path on Linux])

      val client = settings.client.or:
        abort(Link.Error(Link.Error.Reason.MissingSetting(t"client")))

      // With no explicit targets, target every platform the client source names; a local
      // directory names none, so explicit targets are required there.
      val targets: List[Text] =
        if !settings.targets.nil then settings.targets else client.absolve match
          case Packaging.ClientSource.Remote(_, hashes) =>
            hashes.keys.to[List].order(_.s)

          case Packaging.ClientSource.Local(_) =>
            abort(Link.Error(Link.Error.Reason.MissingSetting(t"targets")))

      val packaging =
        Packaging
          ( name         = settings.name,
            targets      = targets,
            delivery     = delivery,
            dependencies = Packaging.Dependencies.FatJar(jar),
            output       = unsafely(t"${out.encode}/${settings.name}".as[Path on Linux]),
            clientSource = client,
            java         = settings.java,
            signing      = settings.signing,
            appId        = settings.appId,
            buildId      = settings.buildId )

      mitigate:
        case error: Packager.Error => Link.Error(Link.Error.Reason.Packaging(t"[${error.code}] ${error.message.text}"))

      . protect:
          Deliverable.Product(unsafely(Packager.pack(packaging).encode.as[Path on Local]))