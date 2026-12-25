use std::collections::{HashMap, HashSet};

use crate::{Header, Kind, ToWorker, Violation, message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Object {
    Text,
    Bytes,
    Environment,
}

/// The worker's record of what the service has sent: which runs are going, which calls wait for
/// an answer, which objects exist. Holds the service to it.
///
/// It keeps ids only; the texts and bytes themselves are the caller's.
#[derive(Debug, Default)]
pub struct Session {
    greeted: bool,
    leaving: bool,
    worn_out: bool,
    /// And by whom.
    is_known_by_whom: bool,
    /// Runs and preparations, with the host calls that wait for an answer.
    runs: HashMap<u32, HashSet<u32>>,
    objects: HashMap<u32, Object>,
    /// There was a run, a preparation or a [`ToWorker::LoadAhead`].
    has_begun: bool,
}

impl Session {
    /// No message has come yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// What the frame `header` belongs to. Before its payload is read.
    pub fn check(&self, header: &Header) -> Result<Kind, Violation> {
        let kind = Kind::to_worker(header.kind)?;
        match (self.greeted, kind == Kind::Hello) {
            (false, false) => Err(Violation::NoHello),
            (true, true) => Err(Violation::OutOfOrder),
            _ => Ok(kind),
        }
    }

    /// Reads a complete message. `None` for one about a run that has ended: it was under way when
    /// the run's end was. The body of [`Kind::Bytes`] and [`Kind::Environment`] is not looked at.
    pub fn receive<'a>(
        &mut self,
        header: &Header,
        body: &'a [u8],
    ) -> Result<Option<ToWorker<'a>>, Violation> {
        let id = header.id;
        let message = message::read(self.check(header)?, body)?;
        match &message {
            ToWorker::Hello => self.greeted = true,
            ToWorker::Start(start) => {
                self.expect(start.code, Object::Text)?;
                for &(_, text) in &start.modules {
                    self.expect(text, Object::Text)?;
                }
                if let Some(environment) = start.environment {
                    self.expect(environment, Object::Environment)?;
                }
                self.begin(id)?;
            }
            ToWorker::Prepare(_) => self.begin(id)?,
            ToWorker::Answer { call, .. } => match self.runs.get_mut(&id) {
                None => return Ok(None),
                Some(calls) => {
                    if !calls.remove(call) {
                        return Err(Violation::UnknownCall);
                    }
                }
            },
            ToWorker::Cancel if !self.runs.contains_key(&id) => return Ok(None),
            ToWorker::Cancel => {}
            ToWorker::Text(_) => self.bring(id, Object::Text)?,
            ToWorker::Bytes => self.bring(id, Object::Bytes)?,
            ToWorker::Environment => self.bring(id, Object::Environment)?,
            ToWorker::Release => {
                self.objects.remove(&id).ok_or(Violation::UnknownObject)?;
            }
            ToWorker::LoadAhead(_) => {
                self.expect(id, Object::Environment)?;
                if std::mem::replace(&mut self.has_begun, true) {
                    return Err(Violation::OutOfOrder);
                }
            }
        }
        Ok(Some(message))
    }

    /// Before a host call is sent. False if `call` is still waiting in this run, or the run has
    /// ended: then it must not be sent.
    #[must_use]
    pub fn called(&mut self, run: u32, call: u32) -> bool {
        self.runs
            .get_mut(&run)
            .is_some_and(|calls| calls.insert(call))
    }

    /// Before the end of a run or a preparation is sent. Nothing about it may be sent after that.
    /// False if it has ended already.
    #[must_use]
    pub fn ended(&mut self, run: u32) -> bool {
        self.runs.remove(&run).is_some()
    }

    /// Before [`Kind::Leaving`] is sent, with id 0 and an empty body: the service gives this
    /// process nothing more. False if that has been said already.
    ///
    /// What the service had sent before it read this still comes out of [`Session::receive`]. A run
    /// or a preparation among it ends as [`Outcome::NotBegun`](crate::Outcome::NotBegun). The service
    /// ends the process when nothing is left in it. The process ends itself after 10 seconds.
    #[must_use]
    pub fn leave(&mut self) -> bool {
        !std::mem::replace(&mut self.leaving, true)
    }

    /// Before [`Kind::WornOut`] is sent, see [`write_worn_out`](crate::write_worn_out): as [`leave`](Self::leave), but no
    /// program was lost, nothing has a deadline, and what still comes may also run. False if this or that has been
    /// said already. After this the process may still leave. If `tenant` is 0, nobody is known to have done it,
    /// and then it may be said once more with a name.
    #[must_use]
    pub fn wear_out(&mut self, tenant: u32) -> bool {
        let is_new = if tenant == 0 {
            !self.worn_out
        } else {
            !self.is_known_by_whom
        };
        if self.leaving || !is_new {
            return false;
        }
        self.worn_out = true;
        self.is_known_by_whom = tenant != 0;
        true
    }

    fn begin(&mut self, run: u32) -> Result<(), Violation> {
        if self.runs.contains_key(&run) {
            return Err(Violation::RunInUse);
        }
        self.runs.insert(run, HashSet::new());
        self.has_begun = true;
        Ok(())
    }

    fn bring(&mut self, id: u32, object: Object) -> Result<(), Violation> {
        if self.objects.contains_key(&id) {
            return Err(Violation::ObjectInUse);
        }
        self.objects.insert(id, object);
        Ok(())
    }

    fn expect(&self, id: u32, object: Object) -> Result<(), Violation> {
        if self.objects.get(&id) == Some(&object) {
            Ok(())
        } else {
            Err(Violation::UnknownObject)
        }
    }
}
