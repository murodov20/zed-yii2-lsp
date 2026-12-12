<?php

namespace app\controllers;

use app\components\RedesignController;

class ReportController extends RedesignController
{
    public function actionSummary()
    {
        return $this->render('summary');
    }
}
